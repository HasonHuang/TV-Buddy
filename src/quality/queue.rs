//! 质量任务队列：槽、任务键、优先级与正文预算。
//!
//! 设计见 `docs/superpowers/specs/2026-12-15-quality-task-queue-design.md` §6.5、§8.1。

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, MutexGuard,
    },
};

use tokio::sync::Notify;

use super::engine::RunTrigger;
use super::state::RunScope;
use super::task_store::{GuardScope, StoredMeasurement};
use super::worker::TaskGroupBudget;
use crate::config::model::Config;

/// 所有排队任务正文的总字节上限。
pub const MAX_QUEUED_BODY_BYTES: usize = 16 * 1024 * 1024;
/// 任务排队超过该秒数后提升一级优先级。
pub const AGING_AFTER_SECS: i64 = 300;
/// 终态父运行的保留时长（秒）。超期且不在最近保留数量内的终态会清理。
pub const TERMINAL_RUN_RETENTION_SECS: i64 = 3_600;
/// 终态父运行至少保留的最近数量。
pub const TERMINAL_RUN_RETENTION_COUNT: usize = 64;
/// 源在检测期间更新时，同一子任务最多自动重跑次数。
pub const MAX_STALE_RETRIES: u32 = 2;

/// 槽键。同步源与手动频道各自成槽。
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SlotKey {
    Source(String),
    ManualChannel { gid: String, cid: String },
}

/// 任务种类。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TaskKind {
    AdmissionSync,
    AdmissionRetry,
    Detect,
}

/// 任务键。同键任务互相替换。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum TaskKey {
    AdmissionSync(SlotKey),
    AdmissionRetry(SlotKey),
    Detect {
        slot: SlotKey,
        scope: String,
        run_id: String,
    },
}

/// 任务优先级。序号大者先派发。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum TaskPriority {
    AdmissionRetry,
    Detect,
    AdmissionSync,
    Manual,
}

/// 协作取消标志。
#[derive(Debug, Clone)]
pub struct CancelFlag(Arc<AtomicBool>);

impl CancelFlag {
    /// 创建未取消的标志。
    pub fn new() -> Self {
        Self(Arc::new(AtomicBool::new(false)))
    }

    /// 置位取消标志。可重复调用。
    pub fn cancel(&self) {
        self.0.store(true, Ordering::SeqCst);
    }

    /// 读取是否已取消。
    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

impl Default for CancelFlag {
    fn default() -> Self {
        Self::new()
    }
}

/// 一条队列任务。
#[derive(Debug, Clone)]
pub struct Task {
    pub task_id: String,
    pub key: TaskKey,
    pub slot: SlotKey,
    pub kind: TaskKind,
    pub source_id: Option<String>,
    pub incarnation: String,
    pub generation: u64,
    pub run_id: Option<String>,
    pub parent_run_id: Option<String>,
    pub scope: Option<RunScope>,
    pub guard_scope: GuardScope,
    pub priority: TaskPriority,
    pub enqueued_at: i64,
    pub include_not_due: bool,
    pub bypass_cache: bool,
    pub body: Option<String>,
    pub body_lazy: bool,
    pub cancel: CancelFlag,
    pub yield_requested: CancelFlag,
}

fn new_task_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

impl Task {
    /// 构造准入同步任务。
    pub fn admission_sync(
        slot: SlotKey,
        source_id: &str,
        incarnation: &str,
        generation: u64,
        body: Option<String>,
        body_lazy: bool,
        now: i64,
    ) -> Self {
        let key = TaskKey::AdmissionSync(slot.clone());
        Self {
            task_id: new_task_id(),
            key,
            slot,
            kind: TaskKind::AdmissionSync,
            source_id: Some(source_id.to_string()),
            incarnation: incarnation.to_string(),
            generation,
            run_id: None,
            parent_run_id: None,
            scope: None,
            guard_scope: GuardScope::Source,
            priority: TaskPriority::AdmissionSync,
            enqueued_at: now,
            include_not_due: false,
            bypass_cache: false,
            body,
            body_lazy,
            cancel: CancelFlag::new(),
            yield_requested: CancelFlag::new(),
        }
    }

    /// 构造准入重试任务。
    pub fn admission_retry(
        slot: SlotKey,
        source_id: &str,
        incarnation: &str,
        generation: u64,
        now: i64,
    ) -> Self {
        let key = TaskKey::AdmissionRetry(slot.clone());
        Self {
            task_id: new_task_id(),
            key,
            slot,
            kind: TaskKind::AdmissionRetry,
            source_id: Some(source_id.to_string()),
            incarnation: incarnation.to_string(),
            generation,
            run_id: None,
            parent_run_id: None,
            scope: None,
            guard_scope: GuardScope::Source,
            priority: TaskPriority::AdmissionRetry,
            enqueued_at: now,
            include_not_due: false,
            bypass_cache: false,
            body: None,
            body_lazy: true,
            cancel: CancelFlag::new(),
            yield_requested: CancelFlag::new(),
        }
    }

    /// 构造检测子任务。
    pub fn detect(
        slot: SlotKey,
        scope: RunScope,
        run_id: &str,
        parent_run_id: &str,
        incarnation: &str,
        generation: u64,
        trigger: TaskTrigger,
    ) -> Self {
        let manual = trigger == TaskTrigger::Manual;
        let source_id = match &slot {
            SlotKey::Source(id) => Some(id.clone()),
            SlotKey::ManualChannel { .. } => None,
        };
        let guard_scope = if matches!(&scope, RunScope::All) {
            GuardScope::All
        } else {
            GuardScope::Source
        };
        let key = TaskKey::Detect {
            slot: slot.clone(),
            scope: scope.scope_label(),
            run_id: run_id.to_string(),
        };
        Self {
            task_id: new_task_id(),
            key,
            slot,
            kind: TaskKind::Detect,
            source_id,
            incarnation: incarnation.to_string(),
            generation,
            run_id: Some(run_id.to_string()),
            parent_run_id: Some(parent_run_id.to_string()),
            scope: Some(scope),
            guard_scope,
            priority: if manual {
                TaskPriority::Manual
            } else {
                TaskPriority::Detect
            },
            enqueued_at: 0,
            include_not_due: manual,
            bypass_cache: manual,
            body: None,
            body_lazy: true,
            cancel: CancelFlag::new(),
            yield_requested: CancelFlag::new(),
        }
    }
}

/// 检测触发方式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskTrigger {
    Periodic,
    Manual,
}

/// 任务统计。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TaskStats {
    pub real_probes: usize,
    pub cache_reused: usize,
    pub host_reused: usize,
    pub tested: usize,
    pub admitted: usize,
    pub removed: usize,
    pub rejected: usize,
    pub skipped: usize,
    pub hidden: usize,
    pub bytes: u64,
    pub duration_ms: u64,
}

/// 样本分类。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SampleClass {
    RealProbe,
    LedgerMeasurementReuse,
    LedgerVerdictReuse,
    CacheReuse,
    HostReuse,
    ManualChannel,
    /// 已从配置移除的结果记录，按记录地址重新探测。
    OrphanResult,
}

/// 样本结论。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SampleOutcome {
    Pass,
    Fail,
    ProbeError,
}

/// 单条任务样本摘要。
#[derive(Debug, Clone, PartialEq)]
pub struct SampleSummary {
    pub slot: SlotKey,
    pub source_id: String,
    pub incarnation: String,
    pub generation: u64,
    pub pending_id: Option<i64>,
    pub candidate_fingerprint: Option<String>,
    pub gid: String,
    pub cid: String,
    pub source_key: String,
    /// 采样时频道地址哈希。用于提交前复核，避免旧测量写到新地址。
    pub url_hash: String,
    /// 手工频道采样时的上游输入指纹。提交前复核解析、请求头与代理。
    pub upstream_fingerprint: String,
    pub identity_key: String,
    pub guard_scope: GuardScope,
    pub outcome: SampleOutcome,
    pub class: SampleClass,
    pub measured_at: i64,
    pub attempts: u32,
    pub probe_group: String,
    pub measurement: Option<StoredMeasurement>,
    pub invalid: bool,
    pub note: Option<String>,
}

/// 任务结束方式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskDisposition {
    Done,
    Superseded,
    Yielded,
    Failed,
}

/// worker 回报的任务结果。
#[derive(Debug, Clone)]
pub struct TaskReport {
    pub task_id: String,
    pub generation: u64,
    pub disposition: TaskDisposition,
    pub stats: TaskStats,
    pub samples: Vec<SampleSummary>,
    pub note: Option<String>,
}

/// 派发给 worker 的任务。
#[derive(Debug, Clone)]
pub struct DispatchedTask {
    pub task: Task,
}

/// 入队结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EnqueueOutcome {
    Queued,
    ReplacedQueued { dropped_task_id: String },
    SupersededRunning { cancelled_task_id: String },
    NotEnqueued,
}

/// 结束任务结果。
#[derive(Debug, Clone)]
pub struct FinishOutcome {
    pub applied: bool,
    pub slot: SlotKey,
    /// Task 8 填值。父运行的全部子任务进入终态时给出父运行 id。
    pub parent_ready: Option<String>,
    /// 任务报告的结束方式。`applied=false` 时不代表已写入。
    pub disposition: TaskDisposition,
}

/// 队列整体快照。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct QueueSnapshot {
    pub queued: usize,
    pub running: usize,
    pub body_bytes: usize,
    pub slots: Vec<SlotSnapshot>,
}

/// 单槽快照。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlotSnapshot {
    pub slot: SlotKey,
    pub running_task: Option<String>,
    pub queued: usize,
    pub queued_kinds: Vec<TaskKind>,
}

/// 单槽状态。
#[derive(Default)]
struct Slot {
    running: Option<Task>,
    queued: Vec<Task>,
}

/// 检测父运行状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParentState {
    Queued,
    Active,
    Paused,
    Done,
    Cancelled,
    Failed,
}

impl ParentState {
    /// 取得父运行状态的小写稳定名称。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Active => "active",
            Self::Paused => "paused",
            Self::Done => "done",
            Self::Cancelled => "cancelled",
            Self::Failed => "failed",
        }
    }

    /// 是否已进入终态。
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Done | Self::Cancelled | Self::Failed)
    }
}

/// 检测父运行种类。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParentKind {
    Manual,
    Periodic,
    SyntheticRetryAll,
}

/// 子任务状态。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChildTaskState {
    Pending,
    Running,
    Done,
    Cancelled,
    Failed,
}

impl ChildTaskState {
    /// 取得子任务状态的小写稳定名称。
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Running => "running",
            Self::Done => "done",
            Self::Cancelled => "cancelled",
            Self::Failed => "failed",
        }
    }
}

/// 父运行中的一个子任务状态。
#[derive(Debug, Clone)]
pub struct ChildState {
    pub task_id: Option<String>,
    pub state: ChildTaskState,
    pub samples: Vec<SampleSummary>,
    /// 因源在检测期间更新而重跑的次数。
    pub retries: u32,
    /// 本子任务累计到父运行的统计。
    pub stats: TaskStats,
}

/// 检测父运行。
#[derive(Debug, Clone)]
pub struct ParentRun {
    pub run_id: String,
    pub trigger: RunTrigger,
    pub scope: RunScope,
    pub kind: ParentKind,
    pub state: ParentState,
    pub cancel: CancelFlag,
    pub created_at: i64,
    pub started_at: Option<i64>,
    pub finished_at: Option<i64>,
    pub children: BTreeMap<SlotKey, ChildState>,
    pub stats: TaskStats,
    pub bypass_cache: bool,
    pub include_not_due: bool,
    pub measure_only: bool,
}

/// 父运行子任务快照。
#[derive(Debug, Clone)]
pub struct ChildSnapshot {
    pub slot: SlotKey,
    pub state: ChildTaskState,
    pub task_id: Option<String>,
    pub retries: u32,
}

/// 父运行快照。
#[derive(Debug, Clone)]
pub struct ParentSnapshot {
    pub run_id: String,
    pub trigger: RunTrigger,
    pub scope: RunScope,
    pub kind: ParentKind,
    pub state: ParentState,
    pub children: Vec<ChildSnapshot>,
    pub stats: TaskStats,
    pub queued_secs: i64,
    pub queue_position: usize,
    pub bypass_cache: bool,
    pub include_not_due: bool,
    pub measure_only: bool,
    pub created_at: i64,
    pub started_at: Option<i64>,
    pub finished_at: Option<i64>,
}

/// 父运行注册结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParentEnqueueOutcome {
    Queued { run_id: String },
    ReplacedQueued { old_run_id: String, run_id: String },
}

/// 队列内部状态。全部字段受同一把锁保护。
#[derive(Default)]
struct QueueInner {
    slots: HashMap<SlotKey, Slot>,
    last_dispatched_slot: Option<SlotKey>,
    next_seq: u64,
    queued_seq: HashMap<String, u64>,
    parents: HashMap<String, ParentRun>,
    parent_budgets: HashMap<String, Arc<TaskGroupBudget>>,
    manual_queue: Vec<String>,
    periodic_queue: Vec<String>,
    active_parent: Option<String>,
    paused_parent: Option<String>,
    parent_ready_sent: HashSet<String>,
}

fn lock_queue(inner: &Mutex<QueueInner>) -> MutexGuard<'_, QueueInner> {
    inner.lock().unwrap_or_else(|error| error.into_inner())
}

fn slot_sort_key(slot: &SlotKey) -> String {
    match slot {
        SlotKey::Source(id) => format!("0:{id}"),
        SlotKey::ManualChannel { gid, cid } => format!("1:{gid}/{cid}"),
    }
}

fn task_body_len(task: &Task) -> usize {
    task.body.as_ref().map_or(0, String::len)
}

/// 运行中的准入任务若被同槽更高有效优先级的排队任务压过，置位让出请求。
///
/// 只检查 `AdmissionSync` / `AdmissionRetry`。检测任务让出走父运行暂停逻辑。
fn request_yield_for_higher_priority_locked(inner: &QueueInner, slot_key: &SlotKey, now: i64) {
    let Some(slot) = inner.slots.get(slot_key) else {
        return;
    };
    let Some(running) = slot.running.as_ref() else {
        return;
    };
    if !matches!(
        running.kind,
        TaskKind::AdmissionSync | TaskKind::AdmissionRetry
    ) {
        return;
    }
    let running_priority = running.priority;
    if slot
        .queued
        .iter()
        .any(|task| effective_priority(task, now) > running_priority)
    {
        running.yield_requested.cancel();
    }
}

/// 计算老化后的有效优先级。手动不提升，准入同步不越过手动。
fn effective_priority(task: &Task, now: i64) -> TaskPriority {
    if task.priority >= TaskPriority::AdmissionSync {
        return task.priority;
    }
    if now.saturating_sub(task.enqueued_at) < AGING_AFTER_SECS {
        return task.priority;
    }
    match task.priority {
        TaskPriority::AdmissionRetry => TaskPriority::Detect,
        TaskPriority::Detect => TaskPriority::AdmissionSync,
        other => other,
    }
}

fn queued_body_bytes(inner: &QueueInner) -> usize {
    inner
        .slots
        .values()
        .flat_map(|slot| slot.queued.iter())
        .map(task_body_len)
        .sum()
}

/// 清空最旧排队正文，直到排队正文总字节不超上限。
fn enforce_body_budget(inner: &mut QueueInner) {
    let mut total = queued_body_bytes(inner);
    while total > MAX_QUEUED_BODY_BYTES {
        let mut oldest: Option<(i64, u64, SlotKey, usize)> = None;
        for (slot_key, slot) in &inner.slots {
            for (index, task) in slot.queued.iter().enumerate() {
                if task.body.is_none() {
                    continue;
                }
                let seq = inner
                    .queued_seq
                    .get(&task.task_id)
                    .copied()
                    .unwrap_or(u64::MAX);
                let candidate = (task.enqueued_at, seq, slot_key.clone(), index);
                let replace = match &oldest {
                    None => true,
                    Some(current) => (candidate.0, candidate.1) < (current.0, current.1),
                };
                if replace {
                    oldest = Some(candidate);
                }
            }
        }
        let Some((_, _, slot_key, index)) = oldest else {
            break;
        };
        let Some(slot) = inner.slots.get_mut(&slot_key) else {
            break;
        };
        let Some(task) = slot.queued.get_mut(index) else {
            break;
        };
        let Some(body) = task.body.take() else {
            break;
        };
        total = total.saturating_sub(body.len());
        task.body_lazy = true;
    }
}

/// 取消一个槽。返回移除的排队任务数和状态是否变化。
fn cancel_slot_locked(inner: &mut QueueInner, slot_key: &SlotKey) -> (usize, bool) {
    let Some(mut slot) = inner.slots.remove(slot_key) else {
        return (0, false);
    };
    let removed = slot.queued.len();
    for task in slot.queued.drain(..) {
        inner.queued_seq.remove(&task.task_id);
    }
    let had_running = slot.running.is_some();
    if let Some(running) = slot.running.as_ref() {
        running.cancel.cancel();
    }
    if had_running {
        inner.slots.insert(slot_key.clone(), slot);
    }
    (removed, removed > 0 || had_running)
}

fn new_pending_child() -> ChildState {
    ChildState {
        task_id: None,
        state: ChildTaskState::Pending,
        samples: Vec::new(),
        retries: 0,
        stats: TaskStats::default(),
    }
}

fn is_parent_terminal(state: ParentState) -> bool {
    state.is_terminal()
}

fn is_child_terminal(state: &ChildTaskState) -> bool {
    matches!(
        state,
        ChildTaskState::Done | ChildTaskState::Cancelled | ChildTaskState::Failed
    )
}

fn task_belongs_to_parent(task: &Task, parent_id: &str) -> bool {
    task.kind == TaskKind::Detect
        && (task.parent_run_id.as_deref() == Some(parent_id)
            || task.run_id.as_deref() == Some(parent_id))
}

fn accumulate_stats(total: &mut TaskStats, delta: &TaskStats) {
    total.real_probes = total.real_probes.saturating_add(delta.real_probes);
    total.cache_reused = total.cache_reused.saturating_add(delta.cache_reused);
    total.host_reused = total.host_reused.saturating_add(delta.host_reused);
    total.tested = total.tested.saturating_add(delta.tested);
    total.admitted = total.admitted.saturating_add(delta.admitted);
    total.removed = total.removed.saturating_add(delta.removed);
    total.rejected = total.rejected.saturating_add(delta.rejected);
    total.skipped = total.skipped.saturating_add(delta.skipped);
    total.hidden = total.hidden.saturating_add(delta.hidden);
    total.bytes = total.bytes.saturating_add(delta.bytes);
    total.duration_ms = total.duration_ms.saturating_add(delta.duration_ms);
}

fn subtract_stats(total: &mut TaskStats, delta: &TaskStats) {
    total.real_probes = total.real_probes.saturating_sub(delta.real_probes);
    total.cache_reused = total.cache_reused.saturating_sub(delta.cache_reused);
    total.host_reused = total.host_reused.saturating_sub(delta.host_reused);
    total.tested = total.tested.saturating_sub(delta.tested);
    total.admitted = total.admitted.saturating_sub(delta.admitted);
    total.removed = total.removed.saturating_sub(delta.removed);
    total.rejected = total.rejected.saturating_sub(delta.rejected);
    total.skipped = total.skipped.saturating_sub(delta.skipped);
    total.hidden = total.hidden.saturating_sub(delta.hidden);
    total.bytes = total.bytes.saturating_sub(delta.bytes);
    total.duration_ms = total.duration_ms.saturating_sub(delta.duration_ms);
}

fn cleanup_empty_slots(inner: &mut QueueInner) {
    inner
        .slots
        .retain(|_, slot| slot.running.is_some() || !slot.queued.is_empty());
}

fn parent_child_task_present(inner: &QueueInner, run_id: &str, slot_key: &SlotKey) -> bool {
    inner.slots.get(slot_key).is_some_and(|slot| {
        slot.running
            .as_ref()
            .is_some_and(|task| task_belongs_to_parent(task, run_id))
            || slot
                .queued
                .iter()
                .any(|task| task_belongs_to_parent(task, run_id))
    })
}

/// 内部入队实现。调用者必须持有队列锁，并负责通知。
fn enqueue_locked(inner: &mut QueueInner, mut task: Task, now: i64) -> EnqueueOutcome {
    if task.enqueued_at == 0 && task.kind == TaskKind::Detect {
        // 检测任务构造时没有时间戳，入队时补齐。
        task.enqueued_at = now;
    }
    let seq = inner.next_seq;
    inner.next_seq = inner.next_seq.wrapping_add(1);
    let task_id = task.task_id.clone();
    let key = task.key.clone();
    let slot_key = task.slot.clone();
    let mut dropped_queued: Option<String> = None;
    let mut superseded_running: Option<String> = None;

    {
        let slot = inner.slots.entry(slot_key.clone()).or_default();
        if let Some(index) = slot.queued.iter().position(|queued| queued.key == key) {
            let old = std::mem::replace(&mut slot.queued[index], task);
            dropped_queued = Some(old.task_id);
        } else {
            if let Some(running) = slot.running.as_ref().filter(|running| running.key == key) {
                running.cancel.cancel();
                superseded_running = Some(running.task_id.clone());
            }
            slot.queued.push(task);
        }
    }
    if let Some(dropped) = dropped_queued.as_deref() {
        inner.queued_seq.remove(dropped);
    }
    inner.queued_seq.insert(task_id, seq);
    request_yield_for_higher_priority_locked(inner, &slot_key, now);
    enforce_body_budget(inner);

    if let Some(cancelled_task_id) = superseded_running {
        EnqueueOutcome::SupersededRunning { cancelled_task_id }
    } else if let Some(dropped_task_id) = dropped_queued {
        EnqueueOutcome::ReplacedQueued { dropped_task_id }
    } else {
        EnqueueOutcome::Queued
    }
}

/// 取得等待队列中的下一个可激活父运行。
fn pop_queued_parent(inner: &mut QueueInner, manual: bool) -> Option<String> {
    loop {
        let id = if manual {
            if inner.manual_queue.is_empty() {
                return None;
            }
            inner.manual_queue.remove(0)
        } else {
            if inner.periodic_queue.is_empty() {
                return None;
            }
            inner.periodic_queue.remove(0)
        };
        if inner
            .parents
            .get(&id)
            .is_some_and(|parent| parent.state == ParentState::Queued)
        {
            return Some(id);
        }
    }
}

/// 将排队或暂停的父运行置为 Active。
fn activate_parent_locked(inner: &mut QueueInner, parent_id: &str, now: i64) {
    if let Some(parent) = inner.parents.get_mut(parent_id) {
        if matches!(parent.state, ParentState::Queued | ParentState::Paused) {
            parent.state = ParentState::Active;
            if parent.started_at.is_none() {
                parent.started_at = Some(now);
            }
        }
    }
    inner.active_parent = Some(parent_id.to_string());
}

/// 为活动父运行的 Pending 子任务入队检测任务，并请求同槽准入同步让出。
fn ensure_active_parent_locked(inner: &mut QueueInner, now: i64) {
    let Some(active_id) = inner.active_parent.clone() else {
        return;
    };
    let Some(parent) = inner.parents.get(&active_id) else {
        return;
    };
    if parent.state != ParentState::Active {
        return;
    }
    let scope = parent.scope.clone();
    let manual = parent.kind == ParentKind::Manual;
    let include_not_due = parent.include_not_due;
    let bypass_cache = parent.bypass_cache;
    let pending_slots: Vec<SlotKey> = parent
        .children
        .iter()
        .filter(|(_, child)| child.state == ChildTaskState::Pending)
        .map(|(slot, _)| slot.clone())
        .collect();
    let child_slots: Vec<SlotKey> = parent.children.keys().cloned().collect();

    for slot_key in pending_slots {
        if parent_child_task_present(inner, &active_id, &slot_key) {
            continue;
        }
        let trigger = if manual {
            TaskTrigger::Manual
        } else {
            TaskTrigger::Periodic
        };
        let mut task = Task::detect(
            slot_key.clone(),
            scope.clone(),
            &active_id,
            &active_id,
            "",
            0,
            trigger,
        );
        task.include_not_due = include_not_due;
        task.bypass_cache = bypass_cache;
        let task_id = task.task_id.clone();
        let _ = enqueue_locked(inner, task, now);
        if let Some(parent) = inner.parents.get_mut(&active_id) {
            if let Some(child) = parent.children.get_mut(&slot_key) {
                if child.state == ChildTaskState::Pending {
                    child.task_id = Some(task_id);
                }
            }
        }
    }

    if manual {
        for slot_key in child_slots {
            request_yield_for_higher_priority_locked(inner, &slot_key, now);
        }
    }
}

/// 推进父运行调度。没有活动父运行时，优先恢复暂停父运行，其次取手动队列，最后取周期队列。
fn advance_parents_locked(inner: &mut QueueInner, now: i64) {
    let active_is_active = inner
        .active_parent
        .as_ref()
        .and_then(|id| inner.parents.get(id))
        .is_some_and(|parent| parent.state == ParentState::Active);
    if !active_is_active {
        inner.active_parent = None;
        if let Some(paused_id) = inner.paused_parent.clone() {
            let can_resume = inner
                .parents
                .get_mut(&paused_id)
                .is_some_and(|parent| parent.state == ParentState::Paused);
            inner.paused_parent = None;
            if can_resume {
                activate_parent_locked(inner, &paused_id, now);
            }
        }
        if inner.active_parent.is_none() {
            if let Some(next_id) = pop_queued_parent(inner, true) {
                activate_parent_locked(inner, &next_id, now);
            } else if let Some(next_id) = pop_queued_parent(inner, false) {
                activate_parent_locked(inner, &next_id, now);
            }
        }
    }
    ensure_active_parent_locked(inner, now);
}

/// 暂停一个活动父运行，停止派发新子任务并要求运行中子任务让出。
fn pause_parent_locked(inner: &mut QueueInner, parent_id: &str) {
    let mut removed_task_ids: Vec<String> = Vec::new();
    let slot_keys: Vec<SlotKey> = inner.slots.keys().cloned().collect();
    for slot_key in slot_keys {
        let mut removed_here: Vec<String> = Vec::new();
        if let Some(slot) = inner.slots.get_mut(&slot_key) {
            slot.queued.retain(|task| {
                let belongs = task_belongs_to_parent(task, parent_id);
                if belongs {
                    removed_here.push(task.task_id.clone());
                }
                !belongs
            });
            if let Some(running) = slot.running.as_ref() {
                if task_belongs_to_parent(running, parent_id) {
                    running.yield_requested.cancel();
                }
            }
        }
        if !removed_here.is_empty() {
            if let Some(parent) = inner.parents.get_mut(parent_id) {
                if let Some(child) = parent.children.get_mut(&slot_key) {
                    if child.state == ChildTaskState::Pending {
                        if let Some(task_id) = child.task_id.as_deref() {
                            if removed_here.iter().any(|id| id == task_id) {
                                child.task_id = None;
                            }
                        }
                    }
                }
            }
            removed_task_ids.extend(removed_here);
        }
    }
    for task_id in removed_task_ids {
        inner.queued_seq.remove(&task_id);
    }
    if let Some(parent) = inner.parents.get_mut(parent_id) {
        parent.state = ParentState::Paused;
    }
    if inner.active_parent.as_deref() == Some(parent_id) {
        inner.active_parent = None;
        inner.paused_parent = Some(parent_id.to_string());
    }
    cleanup_empty_slots(inner);
}

/// 应用一个检测子任务的结束结果。返回首次就绪的父运行 id。
fn apply_child_finish_locked(
    inner: &mut QueueInner,
    parent_id: &str,
    slot_key: &SlotKey,
    running_task_id: &str,
    report: &TaskReport,
) -> Option<String> {
    let parent_state = inner.parents.get(parent_id).map(|parent| parent.state)?;
    if is_parent_terminal(parent_state) {
        if parent_state == ParentState::Cancelled {
            if let Some(parent) = inner.parents.get_mut(parent_id) {
                if let Some(child) = parent.children.get_mut(slot_key) {
                    if !is_child_terminal(&child.state) {
                        child.state = ChildTaskState::Cancelled;
                        child.task_id = None;
                    }
                }
            }
        }
        return None;
    }

    match report.disposition {
        TaskDisposition::Yielded => {
            if let Some(parent) = inner.parents.get_mut(parent_id) {
                if let Some(child) = parent.children.get_mut(slot_key) {
                    child.state = ChildTaskState::Pending;
                    child.task_id = None;
                }
            }
            None
        }
        _ => {
            let child_state = match report.disposition {
                TaskDisposition::Done => ChildTaskState::Done,
                TaskDisposition::Failed => ChildTaskState::Failed,
                TaskDisposition::Superseded => ChildTaskState::Cancelled,
                TaskDisposition::Yielded => ChildTaskState::Pending,
            };
            let mut all_terminal = false;
            if let Some(parent) = inner.parents.get_mut(parent_id) {
                if let Some(child) = parent.children.get_mut(slot_key) {
                    child.state = child_state.clone();
                    child.task_id = Some(running_task_id.to_string());
                    child.stats = report.stats.clone();
                    if child_state == ChildTaskState::Done {
                        child.samples = report.samples.clone();
                    } else {
                        child.samples.clear();
                    }
                }
                accumulate_stats(&mut parent.stats, &report.stats);
                all_terminal = parent
                    .children
                    .values()
                    .all(|child| is_child_terminal(&child.state));
            }
            if all_terminal && !inner.parent_ready_sent.contains(parent_id) {
                inner.parent_ready_sent.insert(parent_id.to_string());
                Some(parent_id.to_string())
            } else {
                None
            }
        }
    }
}

/// 取消一个父运行并清理其子任务。返回是否实际取消。
fn cancel_parent_locked(inner: &mut QueueInner, run_id: &str, now: i64) -> bool {
    let Some(parent_state) = inner.parents.get(run_id).map(|parent| parent.state) else {
        return false;
    };
    if is_parent_terminal(parent_state) {
        return false;
    }

    let mut removed_task_ids: Vec<String> = Vec::new();
    let slot_keys: Vec<SlotKey> = inner.slots.keys().cloned().collect();
    for slot_key in slot_keys {
        let mut removed_here: Vec<String> = Vec::new();
        if let Some(slot) = inner.slots.get_mut(&slot_key) {
            slot.queued.retain(|task| {
                let belongs = task_belongs_to_parent(task, run_id);
                if belongs {
                    removed_here.push(task.task_id.clone());
                }
                !belongs
            });
            if let Some(running) = slot.running.as_ref() {
                if task_belongs_to_parent(running, run_id) {
                    running.cancel.cancel();
                }
            }
        }
        removed_task_ids.extend(removed_here);
    }
    for task_id in removed_task_ids {
        inner.queued_seq.remove(&task_id);
    }
    cleanup_empty_slots(inner);

    if let Some(parent) = inner.parents.get_mut(run_id) {
        parent.state = ParentState::Cancelled;
        parent.finished_at = Some(now);
        parent.cancel.cancel();
        for child in parent.children.values_mut() {
            if !is_child_terminal(&child.state) {
                child.state = ChildTaskState::Cancelled;
                child.task_id = None;
            }
        }
    }
    inner.parent_budgets.remove(run_id);
    let was_active = inner.active_parent.as_deref() == Some(run_id);
    let was_paused = inner.paused_parent.as_deref() == Some(run_id);
    inner.manual_queue.retain(|id| id != run_id);
    inner.periodic_queue.retain(|id| id != run_id);
    if was_active {
        inner.active_parent = None;
    }
    if was_paused {
        inner.paused_parent = None;
    }
    if was_active || (was_paused && inner.active_parent.is_none()) {
        advance_parents_locked(inner, now);
    }
    true
}

fn build_parent_snapshot(inner: &QueueInner, parent: &ParentRun, now: i64) -> ParentSnapshot {
    let queued_secs = match parent.started_at {
        Some(started_at) => started_at.saturating_sub(parent.created_at),
        None => now.saturating_sub(parent.created_at),
    };
    let queue_position = if parent.state == ParentState::Queued && parent.kind == ParentKind::Manual
    {
        inner
            .manual_queue
            .iter()
            .position(|id| id == &parent.run_id)
            .map(|index| index + 1)
            .unwrap_or(0)
    } else {
        0
    };
    let children = parent
        .children
        .iter()
        .map(|(slot, child)| ChildSnapshot {
            slot: slot.clone(),
            state: child.state.clone(),
            task_id: child.task_id.clone(),
            retries: child.retries,
        })
        .collect();
    ParentSnapshot {
        run_id: parent.run_id.clone(),
        trigger: parent.trigger,
        scope: parent.scope.clone(),
        kind: parent.kind,
        state: parent.state,
        children,
        stats: parent.stats.clone(),
        queued_secs,
        queue_position,
        bypass_cache: parent.bypass_cache,
        include_not_due: parent.include_not_due,
        measure_only: parent.measure_only,
        created_at: parent.created_at,
        started_at: parent.started_at,
        finished_at: parent.finished_at,
    }
}

/// 内存任务队列。
pub struct QualityQueue {
    inner: Mutex<QueueInner>,
    notify: Notify,
}

impl QualityQueue {
    /// 创建空队列。
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(QueueInner::default()),
            notify: Notify::new(),
        }
    }

    /// 取得唤醒信号。
    pub fn notify(&self) -> &Notify {
        &self.notify
    }

    /// 入队一个任务。
    ///
    /// 同键排队任务被替换。同键运行任务被置取消，新任务排队。
    pub fn enqueue(&self, task: Task, now: i64) -> EnqueueOutcome {
        let mut inner = lock_queue(&self.inner);
        let outcome = enqueue_locked(&mut inner, task, now);
        drop(inner);
        self.notify.notify_one();
        outcome
    }

    /// 尝试派发一个任务。返回最高有效优先级的排队任务。
    pub fn try_dispatch(&self, now: i64) -> Option<DispatchedTask> {
        let mut inner = lock_queue(&self.inner);
        advance_parents_locked(&mut inner, now);
        let mut slots_sorted: Vec<SlotKey> = inner.slots.keys().cloned().collect();
        slots_sorted.sort_by_key(slot_sort_key);
        let start = inner
            .last_dispatched_slot
            .as_ref()
            .and_then(|last| slots_sorted.iter().position(|slot| slot == last))
            .map(|position| (position + 1) % slots_sorted.len())
            .unwrap_or(0);
        let mut rank: HashMap<SlotKey, usize> = HashMap::with_capacity(slots_sorted.len());
        for (offset, _) in slots_sorted.iter().enumerate() {
            let index = (start + offset) % slots_sorted.len();
            rank.insert(slots_sorted[index].clone(), offset);
        }

        let mut best: Option<(TaskPriority, i64, u64, usize, SlotKey, usize)> = None;
        for (slot_key, slot) in &inner.slots {
            if slot.running.is_some() {
                continue;
            }
            let slot_rank = rank.get(slot_key).copied().unwrap_or(usize::MAX);
            for (index, task) in slot.queued.iter().enumerate() {
                let priority = effective_priority(task, now);
                let seq = inner
                    .queued_seq
                    .get(&task.task_id)
                    .copied()
                    .unwrap_or(u64::MAX);
                let better = match &best {
                    None => true,
                    Some(current) => {
                        priority > current.0
                            || (priority == current.0
                                && (task.enqueued_at < current.1
                                    || (task.enqueued_at == current.1
                                        && (slot_rank < current.3
                                            || (slot_rank == current.3 && seq < current.2)))))
                    }
                };
                if better {
                    best = Some((
                        priority,
                        task.enqueued_at,
                        seq,
                        slot_rank,
                        slot_key.clone(),
                        index,
                    ));
                }
            }
        }

        let (_, _, _, _, slot_key, index) = best?;
        let task = {
            let slot = inner.slots.get_mut(&slot_key)?;
            let task = slot.queued.remove(index);
            slot.running = Some(task.clone());
            task
        };
        inner.queued_seq.remove(&task.task_id);
        inner.last_dispatched_slot = Some(slot_key);
        if task.kind == TaskKind::Detect {
            let parent_id = task.parent_run_id.clone().or_else(|| task.run_id.clone());
            if let Some(parent_id) = parent_id {
                if let Some(parent) = inner.parents.get_mut(&parent_id) {
                    if let Some(child) = parent.children.get_mut(&task.slot) {
                        if child.state != ChildTaskState::Cancelled {
                            child.state = ChildTaskState::Running;
                            child.task_id = Some(task.task_id.clone());
                        }
                    }
                }
            }
        }
        Some(DispatchedTask { task })
    }

    /// 结束一个运行中的任务。按 task_id 与 generation 做 CAS。
    pub fn finish(
        &self,
        task_id: &str,
        generation: u64,
        report: TaskReport,
        now: i64,
    ) -> FinishOutcome {
        let disposition = report.disposition;
        let mut inner = lock_queue(&self.inner);
        let found = inner.slots.iter().find_map(|(slot_key, slot)| {
            slot.running.as_ref().and_then(|running| {
                (running.task_id == task_id).then(|| (slot_key.clone(), running.generation))
            })
        });
        let Some((slot_key, running_generation)) = found else {
            return FinishOutcome {
                applied: false,
                slot: SlotKey::Source(String::new()),
                parent_ready: None,
                disposition,
            };
        };
        if running_generation != generation {
            return FinishOutcome {
                applied: false,
                slot: slot_key,
                parent_ready: None,
                disposition,
            };
        }
        let (running_task, remove_slot) = {
            let slot = inner.slots.get_mut(&slot_key).expect("运行任务所在槽存在");
            let task = slot.running.take().expect("运行任务存在");
            (task, slot.queued.is_empty())
        };
        if remove_slot {
            inner.slots.remove(&slot_key);
        }
        let mut parent_ready = None;
        if running_task.kind == TaskKind::Detect {
            let parent_id = running_task
                .parent_run_id
                .clone()
                .or_else(|| running_task.run_id.clone());
            if let Some(parent_id) = parent_id {
                parent_ready = apply_child_finish_locked(
                    &mut inner,
                    &parent_id,
                    &slot_key,
                    &running_task.task_id,
                    &report,
                );
            }
        }
        advance_parents_locked(&mut inner, now);
        drop(inner);
        self.notify.notify_one();
        FinishOutcome {
            applied: true,
            slot: slot_key,
            parent_ready,
            disposition,
        }
    }

    /// 取消一个槽的排队任务，并置位运行任务取消标志。返回移除的排队任务数。
    pub fn cancel_slot(&self, slot: &SlotKey) -> usize {
        let mut inner = lock_queue(&self.inner);
        let (removed, changed) = cancel_slot_locked(&mut inner, slot);
        drop(inner);
        if changed {
            self.notify.notify_one();
        }
        removed
    }

    /// 取消一个源槽。返回移除的排队任务数。
    pub fn cancel_source(&self, source_id: &str) -> usize {
        let mut inner = lock_queue(&self.inner);
        let keys: Vec<SlotKey> = inner
            .slots
            .keys()
            .filter(|slot| matches!(slot, SlotKey::Source(id) if id == source_id))
            .cloned()
            .collect();
        let mut removed = 0;
        let mut changed = false;
        for key in keys {
            let (count, was_changed) = cancel_slot_locked(&mut inner, &key);
            removed += count;
            changed |= was_changed;
        }
        drop(inner);
        if changed {
            self.notify.notify_one();
        }
        removed
    }

    /// 取消一个手动频道槽。返回移除的排队任务数。
    pub fn cancel_manual_channel(&self, gid: &str, cid: &str) -> usize {
        let slot = SlotKey::ManualChannel {
            gid: gid.to_string(),
            cid: cid.to_string(),
        };
        self.cancel_slot(&slot)
    }

    /// 清空所有排队任务，并置位全部运行任务取消标志。返回受影响任务数。
    pub fn clear_all(&self) -> usize {
        let now = crate::schedule::now_epoch();
        let mut inner = lock_queue(&self.inner);
        let slots = std::mem::take(&mut inner.slots);
        let mut affected = 0;
        let mut retained = HashMap::new();
        for (slot_key, mut slot) in slots {
            affected += slot.queued.len();
            slot.queued.clear();
            if let Some(running) = slot.running.as_ref() {
                running.cancel.cancel();
                affected += 1;
                retained.insert(slot_key, slot);
            }
        }
        inner.slots = retained;
        inner.queued_seq.clear();
        for parent in inner.parents.values_mut() {
            if !is_parent_terminal(parent.state) {
                parent.state = ParentState::Cancelled;
                parent.finished_at = Some(now);
                parent.cancel.cancel();
                for child in parent.children.values_mut() {
                    if !is_child_terminal(&child.state) {
                        child.state = ChildTaskState::Cancelled;
                        child.task_id = None;
                    }
                }
            }
        }
        inner.manual_queue.clear();
        inner.periodic_queue.clear();
        inner.parent_budgets.clear();
        inner.active_parent = None;
        inner.paused_parent = None;
        inner.parent_ready_sent.clear();
        drop(inner);
        if affected > 0 {
            self.notify.notify_one();
        }
        affected
    }

    /// 判断槽是否有运行或排队任务。
    pub fn slot_busy(&self, slot: &SlotKey) -> bool {
        let inner = lock_queue(&self.inner);
        inner
            .slots
            .get(slot)
            .is_some_and(|slot| slot.running.is_some() || !slot.queued.is_empty())
    }

    /// 槽空闲时在队列锁内执行门控收尾回调。
    ///
    /// 槽已有运行任务时返回 `None` 且不执行回调，避免旧任务覆盖新任务阶段。
    /// 回调参数表示该槽当前是否有排队任务。
    pub fn with_idle_slot<R>(&self, slot: &SlotKey, action: impl FnOnce(bool) -> R) -> Option<R> {
        let inner = lock_queue(&self.inner);
        let Some(current) = inner.slots.get(slot) else {
            return Some(action(false));
        };
        if current.running.is_some() {
            return None;
        }
        Some(action(!current.queued.is_empty()))
    }

    /// 取得队列快照。只包含非空槽。
    pub fn snapshot(&self, _now: i64) -> QueueSnapshot {
        let inner = lock_queue(&self.inner);
        let mut queued = 0;
        let mut running = 0;
        let mut body_bytes = 0;
        let mut slots = Vec::new();
        for (slot_key, slot) in &inner.slots {
            let slot_queued = slot.queued.len();
            if slot_queued == 0 && slot.running.is_none() {
                continue;
            }
            queued += slot_queued;
            if slot.running.is_some() {
                running += 1;
            }
            let mut queued_kinds = Vec::with_capacity(slot_queued);
            for task in &slot.queued {
                body_bytes += task_body_len(task);
                queued_kinds.push(task.kind);
            }
            slots.push(SlotSnapshot {
                slot: slot_key.clone(),
                running_task: slot.running.as_ref().map(|task| task.task_id.clone()),
                queued: slot_queued,
                queued_kinds,
            });
        }
        slots.sort_by_key(|slot| slot_sort_key(&slot.slot));
        QueueSnapshot {
            queued,
            running,
            body_bytes,
            slots,
        }
    }

    /// 注册一个检测父运行。
    pub fn register_parent(
        &self,
        mut parent: ParentRun,
        free_slots: Vec<SlotKey>,
        now: i64,
    ) -> ParentEnqueueOutcome {
        let mut inner = lock_queue(&self.inner);
        for slot in free_slots {
            parent
                .children
                .entry(slot)
                .or_insert_with(new_pending_child);
        }
        let run_id = parent.run_id.clone();
        inner.parent_budgets.remove(&run_id);
        parent.started_at = None;
        parent.finished_at = None;
        parent.state = ParentState::Queued;

        let replaced_index = if parent.kind == ParentKind::Manual {
            inner.manual_queue.iter().position(|id| {
                inner.parents.get(id).is_some_and(|old| {
                    old.state == ParentState::Queued
                        && old.kind == ParentKind::Manual
                        && old.scope == parent.scope
                })
            })
        } else {
            None
        };
        let replaced_old = replaced_index.map(|index| inner.manual_queue[index].clone());
        let active_id = inner.active_parent.clone().filter(|id| {
            inner
                .parents
                .get(id)
                .is_some_and(|old| old.state == ParentState::Active)
        });
        let occupied = active_id.is_some() || inner.paused_parent.is_some();
        let preempt = parent.kind == ParentKind::Manual
            && active_id.as_ref().is_some_and(|id| {
                inner
                    .parents
                    .get(id)
                    .is_some_and(|old| old.kind != ParentKind::Manual)
            });
        let should_activate = !occupied || preempt;
        let outcome = if let Some(old_id) = replaced_old.as_ref() {
            ParentEnqueueOutcome::ReplacedQueued {
                old_run_id: old_id.clone(),
                run_id: run_id.clone(),
            }
        } else {
            ParentEnqueueOutcome::Queued {
                run_id: run_id.clone(),
            }
        };

        if let Some(old_id) = replaced_old.as_deref() {
            if let Some(old) = inner.parents.get_mut(old_id) {
                old.state = ParentState::Cancelled;
                old.finished_at = Some(now);
                old.cancel.cancel();
                for child in old.children.values_mut() {
                    if !is_child_terminal(&child.state) {
                        child.state = ChildTaskState::Cancelled;
                        child.task_id = None;
                    }
                }
            }
            inner.parent_budgets.remove(old_id);
        }

        if should_activate {
            if preempt {
                if let Some(active) = active_id {
                    pause_parent_locked(&mut inner, &active);
                }
            }
            parent.state = ParentState::Active;
            parent.started_at = Some(now);
            inner.parents.insert(run_id.clone(), parent);
            inner.active_parent = Some(run_id.clone());
            if let Some(old_id) = replaced_old.as_deref() {
                inner.manual_queue.retain(|id| id != old_id);
            }
        } else {
            let kind = parent.kind;
            parent.state = ParentState::Queued;
            inner.parents.insert(run_id.clone(), parent);
            if let Some(old_id) = replaced_old.as_deref() {
                if let Some(index) = inner.manual_queue.iter().position(|id| id == old_id) {
                    inner.manual_queue[index] = run_id.clone();
                } else {
                    inner.manual_queue.push(run_id.clone());
                }
            } else if kind == ParentKind::Manual {
                inner.manual_queue.push(run_id.clone());
            } else {
                inner.periodic_queue.push(run_id.clone());
            }
        }

        advance_parents_locked(&mut inner, now);
        drop(inner);
        self.notify.notify_one();
        outcome
    }

    /// 结束一个父运行并写入统计。
    pub fn finish_parent(
        &self,
        run_id: &str,
        state: ParentState,
        stats: TaskStats,
        now: i64,
    ) -> bool {
        let mut inner = lock_queue(&self.inner);
        let Some(parent) = inner.parents.get_mut(run_id) else {
            return false;
        };
        if is_parent_terminal(parent.state) || !is_parent_terminal(state) {
            return false;
        }
        parent.state = state;
        parent.finished_at = Some(now);
        parent.stats = stats;
        if state == ParentState::Cancelled {
            parent.cancel.cancel();
        }
        inner.parent_budgets.remove(run_id);
        let was_active = inner.active_parent.as_deref() == Some(run_id);
        let was_paused = inner.paused_parent.as_deref() == Some(run_id);
        inner.manual_queue.retain(|id| id != run_id);
        inner.periodic_queue.retain(|id| id != run_id);
        if was_active {
            inner.active_parent = None;
        }
        if was_paused {
            inner.paused_parent = None;
        }
        if was_active || (was_paused && inner.active_parent.is_none()) {
            advance_parents_locked(&mut inner, now);
        }
        drop(inner);
        self.notify.notify_one();
        true
    }

    /// 把因源版本变化而作废的子任务改回待运行，并重新排队。
    ///
    /// 仅重置 Done 且未超过重跑上限的源子任务。保留其他子任务结果。
    /// 返回是否至少重置了一个子任务。
    pub fn retry_stale_children(&self, run_id: &str, source_ids: &[String], now: i64) -> bool {
        let mut inner = lock_queue(&self.inner);
        let Some(parent) = inner.parents.get(run_id) else {
            return false;
        };
        if parent.state.is_terminal() {
            return false;
        }
        let slots: Vec<SlotKey> = source_ids
            .iter()
            .filter_map(|source_id| {
                let slot = SlotKey::Source(source_id.clone());
                let child = inner.parents.get(run_id)?.children.get(&slot)?;
                (child.state == ChildTaskState::Done && child.retries < MAX_STALE_RETRIES)
                    .then_some(slot)
            })
            .collect();
        if slots.is_empty() {
            return false;
        }
        let mut removed_stats = TaskStats::default();
        for slot in &slots {
            if let Some(child) = inner
                .parents
                .get_mut(run_id)
                .and_then(|parent| parent.children.get_mut(slot))
            {
                accumulate_stats(&mut removed_stats, &child.stats);
                child.state = ChildTaskState::Pending;
                child.task_id = None;
                child.samples.clear();
                child.stats = TaskStats::default();
                child.retries = child.retries.saturating_add(1);
            }
        }
        if let Some(parent) = inner.parents.get_mut(run_id) {
            subtract_stats(&mut parent.stats, &removed_stats);
        }
        inner.parent_ready_sent.remove(run_id);
        let parent_active = inner
            .parents
            .get(run_id)
            .is_some_and(|parent| parent.state == ParentState::Active);
        if parent_active {
            advance_parents_locked(&mut inner, now);
        }
        drop(inner);
        self.notify.notify_one();
        true
    }

    /// 取消父运行。返回受影响的父运行 id。
    ///
    /// 调用方（配置钩子与接口路由）必须先持有 `admission_lock` 再调用本方法，
    /// 以便与 `commit_parent` 的提交串行化，避免提交与取消同时发生。
    pub fn cancel_parent(&self, run_id: Option<&str>, now: i64) -> Option<Vec<String>> {
        let mut inner = lock_queue(&self.inner);
        let target = match run_id {
            Some(id) => {
                let parent = inner.parents.get(id)?;
                if is_parent_terminal(parent.state) {
                    return None;
                }
                id.to_string()
            }
            None => {
                let active_manual = inner.active_parent.as_ref().filter(|id| {
                    inner.parents.get(*id).is_some_and(|parent| {
                        parent.state == ParentState::Active && parent.kind == ParentKind::Manual
                    })
                });
                let paused_manual = inner.paused_parent.as_ref().filter(|id| {
                    inner.parents.get(*id).is_some_and(|parent| {
                        parent.state == ParentState::Paused && parent.kind == ParentKind::Manual
                    })
                });
                active_manual.or(paused_manual)?.clone()
            }
        };
        if !cancel_parent_locked(&mut inner, &target, now) {
            return None;
        }
        drop(inner);
        self.notify.notify_one();
        Some(vec![target])
    }

    /// 清理超过保留范围的终态父运行。
    ///
    /// 终态保留规则：完成时间在 [`TERMINAL_RUN_RETENTION_SECS`] 内，或属于最近
    /// [`TERMINAL_RUN_RETENTION_COUNT`] 个终态父运行。返回移除的数量。
    pub fn prune_terminal_runs(&self, now: i64) -> usize {
        let mut inner = lock_queue(&self.inner);
        let mut terminals: Vec<(i64, i64, String)> = inner
            .parents
            .iter()
            .filter(|(_, parent)| parent.state.is_terminal())
            .map(|(run_id, parent)| {
                (
                    parent.finished_at.unwrap_or(parent.created_at),
                    parent.created_at,
                    run_id.clone(),
                )
            })
            .collect();
        if terminals.is_empty() {
            return 0;
        }
        terminals.sort_by(|left, right| {
            right
                .0
                .cmp(&left.0)
                .then_with(|| right.1.cmp(&left.1))
                .then_with(|| right.2.cmp(&left.2))
        });
        let mut removed = 0;
        for (index, (finished_at, _, run_id)) in terminals.into_iter().enumerate() {
            let recent = now.saturating_sub(finished_at) <= TERMINAL_RUN_RETENTION_SECS;
            if recent || index < TERMINAL_RUN_RETENTION_COUNT {
                continue;
            }
            inner.parents.remove(&run_id);
            inner.parent_budgets.remove(&run_id);
            inner.parent_ready_sent.remove(&run_id);
            removed += 1;
        }
        removed
    }

    /// 当前应展示的父运行快照：活动、暂停、最早排队，最后是最近终态。
    pub fn current_parent_snapshot(&self, now: i64) -> Option<ParentSnapshot> {
        let inner = lock_queue(&self.inner);
        let active = inner
            .active_parent
            .as_ref()
            .and_then(|id| inner.parents.get(id))
            .filter(|parent| parent.state == ParentState::Active);
        let paused = inner
            .paused_parent
            .as_ref()
            .and_then(|id| inner.parents.get(id))
            .filter(|parent| parent.state == ParentState::Paused);
        let queued_manual = inner
            .manual_queue
            .iter()
            .find_map(|id| inner.parents.get(id))
            .filter(|parent| parent.state == ParentState::Queued);
        let queued_periodic = inner
            .periodic_queue
            .iter()
            .find_map(|id| inner.parents.get(id))
            .filter(|parent| parent.state == ParentState::Queued);
        let latest_terminal = inner
            .parents
            .values()
            .filter(|parent| parent.state.is_terminal())
            .max_by(|left, right| {
                let left_key = (
                    left.finished_at.unwrap_or(left.created_at),
                    left.created_at,
                    &left.run_id,
                );
                let right_key = (
                    right.finished_at.unwrap_or(right.created_at),
                    right.created_at,
                    &right.run_id,
                );
                left_key.cmp(&right_key)
            });
        let parent = active
            .or(paused)
            .or(queued_manual)
            .or(queued_periodic)
            .or(latest_terminal)?;
        Some(build_parent_snapshot(&inner, parent, now))
    }

    /// 取得一个父运行快照。
    pub fn parent_snapshot(&self, run_id: &str, now: i64) -> Option<ParentSnapshot> {
        let inner = lock_queue(&self.inner);
        inner
            .parents
            .get(run_id)
            .map(|parent| build_parent_snapshot(&inner, parent, now))
    }

    /// 取得或懒创建父运行共享预算。父运行不存在或已终态时返回 `None`。
    ///
    /// 预算绑定父运行取消标志，并持有独立未触发的让出标志。
    pub fn parent_budget(&self, run_id: &str, config: &Config) -> Option<Arc<TaskGroupBudget>> {
        let mut inner = lock_queue(&self.inner);
        let (cancel, terminal) = {
            let parent = inner.parents.get(run_id)?;
            (parent.cancel.clone(), parent.state.is_terminal())
        };
        if terminal {
            return None;
        }
        if let Some(budget) = inner.parent_budgets.get(run_id) {
            return Some(budget.clone());
        }
        let budget = Arc::new(TaskGroupBudget::from_config(
            config,
            cancel,
            CancelFlag::new(),
        ));
        inner
            .parent_budgets
            .insert(run_id.to_string(), budget.clone());
        Some(budget)
    }

    /// 取得全部父运行快照。
    pub fn parent_runs(&self, now: i64) -> Vec<ParentSnapshot> {
        let inner = lock_queue(&self.inner);
        let mut ids: Vec<(i64, String)> = inner
            .parents
            .values()
            .map(|parent| (parent.created_at, parent.run_id.clone()))
            .collect();
        ids.sort();
        ids.into_iter()
            .filter_map(|(_, id)| {
                inner
                    .parents
                    .get(&id)
                    .map(|parent| build_parent_snapshot(&inner, parent, now))
            })
            .collect()
    }

    /// 汇总一个父运行的全部子任务样本。
    pub fn parent_samples(&self, run_id: &str) -> Option<Vec<SampleSummary>> {
        let inner = lock_queue(&self.inner);
        let parent = inner.parents.get(run_id)?;
        let mut samples = Vec::new();
        for child in parent.children.values() {
            samples.extend(child.samples.iter().cloned());
        }
        Some(samples)
    }

    /// 汇总父运行中已完成子任务的样本。取消、替换与失败的子任务样本不参与父提交。
    pub fn parent_done_samples(&self, run_id: &str) -> Option<Vec<SampleSummary>> {
        let inner = lock_queue(&self.inner);
        let parent = inner.parents.get(run_id)?;
        let mut samples = Vec::new();
        for child in parent.children.values() {
            if child.state == ChildTaskState::Done {
                samples.extend(child.samples.iter().cloned());
            }
        }
        Some(samples)
    }

    /// 当前活动或暂停的父运行 id。
    pub fn active_parent_id(&self) -> Option<String> {
        let inner = lock_queue(&self.inner);
        if let Some(id) = inner.active_parent.as_ref() {
            if inner
                .parents
                .get(id)
                .is_some_and(|parent| parent.state == ParentState::Active)
            {
                return Some(id.clone());
            }
        }
        if let Some(id) = inner.paused_parent.as_ref() {
            if inner
                .parents
                .get(id)
                .is_some_and(|parent| parent.state == ParentState::Paused)
            {
                return Some(id.clone());
            }
        }
        None
    }
}

impl Default for QualityQueue {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source(id: &str) -> SlotKey {
        SlotKey::Source(id.to_string())
    }

    fn manual(gid: &str, cid: &str) -> SlotKey {
        SlotKey::ManualChannel {
            gid: gid.to_string(),
            cid: cid.to_string(),
        }
    }

    fn done_report(task: &Task) -> TaskReport {
        TaskReport {
            task_id: task.task_id.clone(),
            generation: task.generation,
            disposition: TaskDisposition::Done,
            stats: TaskStats::default(),
            samples: Vec::new(),
            note: None,
        }
    }

    #[test]
    fn same_slot_tasks_are_serial() {
        let queue = QualityQueue::new();
        let slot = source("s1");
        let a = Task::admission_sync(slot.clone(), "s1", "inc", 1, None, false, 1000);
        let b = Task::admission_retry(slot.clone(), "s1", "inc", 1, 1000);
        assert_eq!(queue.enqueue(a.clone(), 1000), EnqueueOutcome::Queued);
        assert_eq!(queue.enqueue(b.clone(), 1000), EnqueueOutcome::Queued);

        let first = queue.try_dispatch(1000).expect("第一个任务");
        assert_eq!(first.task.task_id, a.task_id, "准入同步优先");
        assert!(queue.try_dispatch(1000).is_none(), "同槽串行");
        let outcome = queue.finish(
            &first.task.task_id,
            first.task.generation,
            done_report(&first.task),
            1000,
        );
        assert!(outcome.applied);
        let second = queue.try_dispatch(1000).expect("第二个任务");
        assert_eq!(second.task.task_id, b.task_id);
        assert!(queue.try_dispatch(1000).is_none());
    }

    #[test]
    fn sync_and_retry_coexist_and_priority_orders_tasks() {
        let queue = QualityQueue::new();
        let retry_slot = source("retry");
        let detect_slot = source("detect");
        let sync_slot = source("sync");
        let manual_slot = manual("g1", "c1");

        let retry = Task::admission_retry(retry_slot, "retry", "inc", 1, 1000);
        let detect = Task::detect(
            detect_slot,
            RunScope::Source("detect".into()),
            "run-detect",
            "parent-detect",
            "inc",
            1,
            TaskTrigger::Periodic,
        );
        let sync = Task::admission_sync(sync_slot, "sync", "inc", 1, None, false, 1000);
        let manual_task = Task::detect(
            manual_slot,
            RunScope::Channel("g1".into(), "c1".into()),
            "run-manual",
            "parent-manual",
            "inc",
            0,
            TaskTrigger::Manual,
        );

        queue.enqueue(retry.clone(), 1000);
        queue.enqueue(detect.clone(), 1000);
        queue.enqueue(sync.clone(), 1000);
        queue.enqueue(manual_task.clone(), 1000);

        let mut order = Vec::new();
        for _ in 0..4 {
            let dispatched = queue.try_dispatch(1000).expect("有待派发任务");
            order.push(dispatched.task.task_id.clone());
            let outcome = queue.finish(
                &dispatched.task.task_id,
                dispatched.task.generation,
                done_report(&dispatched.task),
                1000,
            );
            assert!(outcome.applied);
        }
        assert_eq!(
            order,
            vec![
                manual_task.task_id,
                sync.task_id,
                detect.task_id,
                retry.task_id
            ]
        );
        assert!(queue.try_dispatch(1000).is_none());
    }

    #[test]
    fn admission_retry_does_not_replace_admission_sync() {
        let queue = QualityQueue::new();
        let slot = source("s1");
        let sync1 = Task::admission_sync(slot.clone(), "s1", "inc", 1, None, false, 1000);
        let retry1 = Task::admission_retry(slot.clone(), "s1", "inc", 1, 1000);
        assert_eq!(queue.enqueue(sync1.clone(), 1000), EnqueueOutcome::Queued);
        assert_eq!(queue.enqueue(retry1.clone(), 1000), EnqueueOutcome::Queued);
        assert_eq!(queue.snapshot(1000).queued, 2, "两条共存");

        let sync2 = Task::admission_sync(slot.clone(), "s1", "inc", 2, None, false, 1000);
        assert_eq!(
            queue.enqueue(sync2.clone(), 1000),
            EnqueueOutcome::ReplacedQueued {
                dropped_task_id: sync1.task_id.clone()
            }
        );
        let snap = queue.snapshot(1000);
        assert_eq!(snap.queued, 2, "替换同步不得动重试");
        assert_eq!(snap.slots[0].queued_kinds.len(), 2);

        let retry2 = Task::admission_retry(slot.clone(), "s1", "inc", 2, 1000);
        assert_eq!(
            queue.enqueue(retry2.clone(), 1000),
            EnqueueOutcome::ReplacedQueued {
                dropped_task_id: retry1.task_id.clone()
            }
        );
        let snap = queue.snapshot(1000);
        assert_eq!(snap.queued, 2, "替换重试不得动同步");

        let first = queue.try_dispatch(1000).expect("同步先派发");
        assert_eq!(first.task.task_id, sync2.task_id);
        queue.finish(
            &first.task.task_id,
            first.task.generation,
            done_report(&first.task),
            1000,
        );
        let second = queue.try_dispatch(1000).expect("重试随后派发");
        assert_eq!(second.task.task_id, retry2.task_id);
    }

    #[test]
    fn same_detect_key_replaces_queued_detect() {
        let queue = QualityQueue::new();
        let slot = source("s1");
        let first = Task::detect(
            slot.clone(),
            RunScope::Source("s1".into()),
            "run-1",
            "parent",
            "inc",
            1,
            TaskTrigger::Periodic,
        );
        let second = Task::detect(
            slot.clone(),
            RunScope::Source("s1".into()),
            "run-1",
            "parent",
            "inc",
            1,
            TaskTrigger::Periodic,
        );
        assert_eq!(queue.enqueue(first.clone(), 1000), EnqueueOutcome::Queued);
        assert_eq!(
            queue.enqueue(second.clone(), 1000),
            EnqueueOutcome::ReplacedQueued {
                dropped_task_id: first.task_id.clone()
            }
        );
        assert_eq!(queue.snapshot(1000).queued, 1, "同键替换不增长");

        let other_run = Task::detect(
            slot.clone(),
            RunScope::Source("s1".into()),
            "run-2",
            "parent-2",
            "inc",
            1,
            TaskTrigger::Periodic,
        );
        assert_eq!(
            queue.enqueue(other_run.clone(), 1000),
            EnqueueOutcome::Queued
        );
        assert_eq!(queue.snapshot(1000).queued, 2, "run_id 不同则共存");

        let other_scope = Task::detect(
            slot.clone(),
            RunScope::Group("g1".into()),
            "run-1",
            "parent",
            "inc",
            1,
            TaskTrigger::Periodic,
        );
        assert_eq!(
            queue.enqueue(other_scope.clone(), 1000),
            EnqueueOutcome::Queued
        );
        assert_eq!(queue.snapshot(1000).queued, 3, "scope 不同则共存");
    }

    #[test]
    fn enqueue_same_key_supersedes_running_and_queues_new() {
        let queue = QualityQueue::new();
        let slot = source("s1");
        let a = Task::admission_sync(slot.clone(), "s1", "inc", 1, None, false, 1000);
        let b = Task::admission_sync(slot.clone(), "s1", "inc", 2, None, false, 1001);
        assert_eq!(queue.enqueue(a.clone(), 1000), EnqueueOutcome::Queued);
        let dispatched = queue.try_dispatch(1000).expect("派发 A");
        assert_eq!(dispatched.task.task_id, a.task_id);

        let outcome = queue.enqueue(b.clone(), 1001);
        assert_eq!(
            outcome,
            EnqueueOutcome::SupersededRunning {
                cancelled_task_id: a.task_id.clone()
            }
        );
        assert!(dispatched.task.cancel.is_cancelled(), "运行任务被置取消");
        assert!(!b.cancel.is_cancelled(), "新任务未被取消");
        let snap = queue.snapshot(1001);
        assert_eq!(snap.running, 1);
        assert_eq!(snap.queued, 1);

        let finished = queue.finish(
            &a.task_id,
            a.generation,
            done_report(&dispatched.task),
            1001,
        );
        assert!(finished.applied);
        let next = queue.try_dispatch(1001).expect("B 可派发");
        assert_eq!(next.task.task_id, b.task_id);
    }

    #[test]
    fn aging_promotes_one_level_after_300s_but_not_above_manual() {
        let queue = QualityQueue::new();
        let retry_slot = source("aged-retry");
        let detect_slot = source("fresh-detect");
        let retry = Task::admission_retry(retry_slot, "aged-retry", "inc", 1, 699);
        let detect = Task::detect(
            detect_slot,
            RunScope::Source("fresh-detect".into()),
            "run-detect",
            "parent",
            "inc",
            1,
            TaskTrigger::Periodic,
        );
        queue.enqueue(retry.clone(), 1000);
        queue.enqueue(detect.clone(), 1000);
        let first = queue.try_dispatch(1000).expect("有待派发任务");
        assert_eq!(
            first.task.task_id, retry.task_id,
            "老化任务提升一级后先派发"
        );

        let queue = QualityQueue::new();
        let sync_slot = source("aged-sync");
        let manual_slot = manual("g1", "c1");
        let sync = Task::admission_sync(sync_slot, "aged-sync", "inc", 1, None, false, 699);
        let manual_task = Task::detect(
            manual_slot,
            RunScope::Channel("g1".into(), "c1".into()),
            "run-manual",
            "parent",
            "inc",
            0,
            TaskTrigger::Manual,
        );
        queue.enqueue(sync.clone(), 1000);
        queue.enqueue(manual_task.clone(), 1000);
        let first = queue.try_dispatch(1000).expect("有待派发任务");
        assert_eq!(
            first.task.task_id, manual_task.task_id,
            "手动优先级不可越过"
        );
    }

    #[test]
    fn body_budget_drops_oldest_and_marks_lazy() {
        let queue = QualityQueue::new();
        let body_size = 6 * 1024 * 1024;
        let body = "a".repeat(body_size);
        let mut tasks = Vec::new();
        for index in 0..4 {
            let slot = source(&format!("s{index}"));
            let task = Task::admission_sync(
                slot,
                &format!("s{index}"),
                "inc",
                1,
                Some(body.clone()),
                false,
                1000 + index,
            );
            assert_eq!(queue.enqueue(task.clone(), 1000), EnqueueOutcome::Queued);
            tasks.push(task);
        }

        let snap = queue.snapshot(1000);
        assert!(
            snap.body_bytes <= MAX_QUEUED_BODY_BYTES,
            "排队正文不得超预算"
        );
        assert_eq!(snap.body_bytes, 2 * body_size, "仅最旧两条被清空");

        let mut dispatched_tasks = Vec::new();
        for _ in 0..4 {
            let dispatched = queue.try_dispatch(1000).expect("有待派发任务");
            let outcome = queue.finish(
                &dispatched.task.task_id,
                dispatched.task.generation,
                done_report(&dispatched.task),
                1000,
            );
            assert!(outcome.applied);
            dispatched_tasks.push(dispatched.task);
        }
        assert!(dispatched_tasks[0].body.is_none(), "最旧正文被清空");
        assert!(dispatched_tasks[0].body_lazy, "最旧标记为 lazy");
        assert!(dispatched_tasks[1].body.is_none(), "次旧正文被清空");
        assert!(dispatched_tasks[1].body_lazy, "次旧标记为 lazy");
        assert_eq!(
            dispatched_tasks[2].body.as_deref().map(str::len),
            Some(body_size),
            "较新正文仍在"
        );
        assert!(!dispatched_tasks[2].body_lazy);
        assert_eq!(
            dispatched_tasks[3].body.as_deref().map(str::len),
            Some(body_size),
            "最新正文仍在"
        );
        assert!(!dispatched_tasks[3].body_lazy);
    }

    #[test]
    fn finish_cas_ignores_unknown_or_stale_task_id() {
        let queue = QualityQueue::new();
        let slot = source("s1");
        let a = Task::admission_sync(slot.clone(), "s1", "inc", 1, None, false, 1000);
        queue.enqueue(a.clone(), 1000);
        let dispatched = queue.try_dispatch(1000).expect("派发 A");
        let report = done_report(&dispatched.task);

        let wrong = queue.finish("unknown-task", a.generation, report.clone(), 1000);
        assert!(!wrong.applied);
        assert!(queue.slot_busy(&slot), "错误 task_id 不得清槽");

        let stale = queue.finish(&a.task_id, a.generation + 1, report.clone(), 1000);
        assert!(!stale.applied);
        assert!(queue.slot_busy(&slot), "旧 generation 不得清槽");
        assert_eq!(queue.snapshot(1000).running, 1);

        let applied = queue.finish(&a.task_id, a.generation, report, 1000);
        assert!(applied.applied);
        assert_eq!(applied.slot, slot);
        assert!(applied.parent_ready.is_none());
        assert!(!queue.slot_busy(&slot), "正确 finish 后槽空闲");
        assert_eq!(queue.snapshot(1000).running, 0);
    }

    #[test]
    fn cancel_slot_marks_running_and_removes_queued() {
        let queue = QualityQueue::new();
        let slot = source("s1");
        let other = source("s2");
        let sync = Task::admission_sync(slot.clone(), "s1", "inc", 1, None, false, 1000);
        let retry = Task::admission_retry(slot.clone(), "s1", "inc", 1, 1000);
        let other_task = Task::admission_sync(other.clone(), "s2", "inc", 1, None, false, 1000);
        queue.enqueue(sync.clone(), 1000);
        queue.enqueue(retry.clone(), 1000);
        queue.enqueue(other_task.clone(), 1000);
        let running = queue.try_dispatch(1000).expect("派发同步");
        assert_eq!(running.task.task_id, sync.task_id);

        let removed = queue.cancel_slot(&slot);
        assert_eq!(removed, 1, "返回移除的排队任务数");
        assert!(running.task.cancel.is_cancelled(), "运行任务置取消");
        assert!(queue.slot_busy(&slot), "运行任务未结束时槽仍忙");
        assert_eq!(queue.snapshot(1000).queued, 1, "另一槽保持排队");

        let queue = QualityQueue::new();
        let a = Task::admission_sync(slot.clone(), "s1", "inc", 1, None, false, 1000);
        let b = Task::admission_retry(slot.clone(), "s1", "inc", 1, 1000);
        let kept = Task::admission_sync(other.clone(), "s2", "inc", 1, None, false, 1000);
        queue.enqueue(a.clone(), 1000);
        let running_a = queue.try_dispatch(1000).expect("派发");
        queue.enqueue(b, 1000);
        queue.enqueue(kept, 1000);
        let removed = queue.cancel_source("s1");
        assert_eq!(removed, 1);
        assert!(running_a.task.cancel.is_cancelled());
        assert_eq!(queue.snapshot(1000).queued, 1, "其他源不受影响");

        let queue = QualityQueue::new();
        let m = manual("g1", "c1");
        let m1 = Task::detect(
            m.clone(),
            RunScope::Channel("g1".into(), "c1".into()),
            "run-1",
            "parent",
            "inc",
            0,
            TaskTrigger::Manual,
        );
        let m2 = Task::detect(
            m.clone(),
            RunScope::Channel("g1".into(), "c1".into()),
            "run-2",
            "parent",
            "inc",
            0,
            TaskTrigger::Manual,
        );
        queue.enqueue(m1.clone(), 1000);
        queue.enqueue(m2, 1000);
        let running_m = queue.try_dispatch(1000).expect("派发手动");
        assert_eq!(running_m.task.task_id, m1.task_id);
        assert_eq!(queue.cancel_manual_channel("g1", "c1"), 1);
        assert!(running_m.task.cancel.is_cancelled());

        let queue = QualityQueue::new();
        queue.enqueue(
            Task::admission_sync(source("s1"), "s1", "inc", 1, None, false, 1000),
            1000,
        );
        let running = queue.try_dispatch(1000).expect("派发");
        queue.enqueue(
            Task::admission_retry(source("s1"), "s1", "inc", 1, 1000),
            1000,
        );
        queue.enqueue(
            Task::admission_sync(source("s2"), "s2", "inc", 1, None, false, 1000),
            1000,
        );
        assert_eq!(queue.clear_all(), 3, "排队 2 条加运行 1 条");
        assert!(running.task.cancel.is_cancelled());
        assert_eq!(queue.snapshot(1000).queued, 0);
        assert_eq!(queue.snapshot(1000).running, 1, "运行任务等待 finish");
    }

    fn stats_with_tested(tested: usize) -> TaskStats {
        TaskStats {
            tested,
            ..TaskStats::default()
        }
    }

    fn report_for(
        dispatched: &DispatchedTask,
        disposition: TaskDisposition,
        stats: TaskStats,
        samples: Vec<SampleSummary>,
    ) -> TaskReport {
        let task = &dispatched.task;
        TaskReport {
            task_id: task.task_id.clone(),
            generation: task.generation,
            disposition,
            stats,
            samples,
            note: None,
        }
    }

    fn sample(slot: SlotKey) -> SampleSummary {
        SampleSummary {
            slot,
            source_id: "s1".to_string(),
            incarnation: "inc".to_string(),
            generation: 1,
            pending_id: None,
            candidate_fingerprint: None,
            gid: "g1".to_string(),
            cid: "c1".to_string(),
            source_key: "key".to_string(),
            url_hash: String::new(),
            upstream_fingerprint: String::new(),
            identity_key: "identity".to_string(),
            guard_scope: GuardScope::Source,
            outcome: SampleOutcome::Pass,
            class: SampleClass::RealProbe,
            measured_at: 1000,
            attempts: 0,
            probe_group: "probe".to_string(),
            measurement: None,
            invalid: false,
            note: None,
        }
    }

    fn detect_parent(
        run_id: &str,
        kind: ParentKind,
        scope: RunScope,
        trigger: RunTrigger,
        slots: &[SlotKey],
        now: i64,
    ) -> ParentRun {
        let mut children = BTreeMap::new();
        for slot in slots {
            children.insert(
                slot.clone(),
                ChildState {
                    task_id: None,
                    state: ChildTaskState::Pending,
                    samples: Vec::new(),
                    retries: 0,
                    stats: TaskStats::default(),
                },
            );
        }
        let manual = kind == ParentKind::Manual;
        ParentRun {
            run_id: run_id.to_string(),
            trigger,
            scope,
            kind,
            state: ParentState::Queued,
            cancel: CancelFlag::new(),
            created_at: now,
            started_at: None,
            finished_at: None,
            children,
            stats: TaskStats::default(),
            bypass_cache: manual,
            include_not_due: manual,
            measure_only: false,
        }
    }

    #[test]
    fn all_parent_children_dispatch_per_slot_and_ready_after_all_terminal() {
        let queue = QualityQueue::new();
        let s1 = source("s1");
        let s2 = source("s2");
        let parent = detect_parent(
            "run-all",
            ParentKind::Periodic,
            RunScope::All,
            RunTrigger::Schedule,
            &[s1.clone(), s2.clone()],
            1000,
        );
        assert_eq!(
            queue.register_parent(parent, vec![s1.clone(), s2.clone()], 1000),
            ParentEnqueueOutcome::Queued {
                run_id: "run-all".to_string()
            }
        );
        let snap = queue.parent_snapshot("run-all", 1000).expect("父运行存在");
        assert_eq!(snap.state, ParentState::Active);
        assert_eq!(snap.children.len(), 2);
        assert!(snap
            .children
            .iter()
            .all(|child| child.state == ChildTaskState::Pending));
        assert_eq!(queue.active_parent_id().as_deref(), Some("run-all"));

        let first = queue.try_dispatch(1000).expect("第一个子任务");
        let second = queue.try_dispatch(1000).expect("第二个子任务");
        assert!(queue.try_dispatch(1000).is_none(), "两个槽各派发一个");
        assert_eq!(first.task.kind, TaskKind::Detect);
        assert_eq!(second.task.kind, TaskKind::Detect);
        assert_eq!(first.task.parent_run_id.as_deref(), Some("run-all"));
        let first_slot = first.task.slot.clone();
        let second_slot = second.task.slot.clone();
        assert_ne!(first_slot, second_slot);

        let report1 = report_for(
            &first,
            TaskDisposition::Done,
            stats_with_tested(1),
            vec![sample(first_slot.clone())],
        );
        let outcome1 = queue.finish(&first.task.task_id, first.task.generation, report1, 1001);
        assert!(outcome1.applied);
        assert!(outcome1.parent_ready.is_none());
        let snap = queue.parent_snapshot("run-all", 1001).expect("父运行存在");
        assert_eq!(snap.state, ParentState::Active);
        assert_eq!(snap.stats.tested, 1);
        assert_eq!(
            snap.children
                .iter()
                .find(|child| child.slot == first_slot)
                .expect("第一个子任务")
                .state,
            ChildTaskState::Done
        );
        assert_eq!(
            snap.children
                .iter()
                .find(|child| child.slot == second_slot)
                .expect("第二个子任务")
                .state,
            ChildTaskState::Running
        );

        let report2 = report_for(
            &second,
            TaskDisposition::Done,
            stats_with_tested(1),
            vec![sample(second_slot.clone())],
        );
        let outcome2 = queue.finish(&second.task.task_id, second.task.generation, report2, 1002);
        assert!(outcome2.applied);
        assert_eq!(outcome2.parent_ready.as_deref(), Some("run-all"));
        let snap = queue.parent_snapshot("run-all", 1002).expect("父运行存在");
        assert_eq!(snap.state, ParentState::Active, "父状态仍 Active 等待提交");
        assert_eq!(snap.stats.tested, 2);
        assert!(snap
            .children
            .iter()
            .all(|child| child.state == ChildTaskState::Done));
        assert_eq!(queue.parent_samples("run-all").expect("样本存在").len(), 2);

        let duplicate = queue.finish(
            &second.task.task_id,
            second.task.generation,
            report_for(
                &second,
                TaskDisposition::Done,
                TaskStats::default(),
                Vec::new(),
            ),
            1003,
        );
        assert!(!duplicate.applied);
        assert!(duplicate.parent_ready.is_none());
    }

    #[test]
    fn manual_parent_pauses_periodic_at_child_boundary_and_resumes() {
        let queue = QualityQueue::new();
        let s1 = source("s1");
        let s2 = source("s2");
        let periodic = detect_parent(
            "periodic",
            ParentKind::Periodic,
            RunScope::All,
            RunTrigger::Schedule,
            &[s1.clone(), s2.clone()],
            1000,
        );
        assert_eq!(
            queue.register_parent(periodic, vec![s1.clone(), s2.clone()], 1000),
            ParentEnqueueOutcome::Queued {
                run_id: "periodic".to_string()
            }
        );
        let p1 = queue.try_dispatch(1000).expect("周期子任务 1");
        let p2 = queue.try_dispatch(1000).expect("周期子任务 2");
        assert_eq!(p1.task.parent_run_id.as_deref(), Some("periodic"));
        assert_eq!(p2.task.parent_run_id.as_deref(), Some("periodic"));
        let p1_slot = p1.task.slot.clone();
        let p2_slot = p2.task.slot.clone();

        let manual = detect_parent(
            "manual",
            ParentKind::Manual,
            RunScope::Source("s1".to_string()),
            RunTrigger::Manual,
            std::slice::from_ref(&s1),
            1010,
        );
        assert_eq!(
            queue.register_parent(manual, vec![s1.clone()], 1010),
            ParentEnqueueOutcome::Queued {
                run_id: "manual".to_string()
            }
        );
        let periodic_snap = queue
            .parent_snapshot("periodic", 1010)
            .expect("周期父运行存在");
        assert_eq!(periodic_snap.state, ParentState::Paused);
        assert_eq!(
            queue
                .parent_snapshot("manual", 1010)
                .expect("手动父运行存在")
                .state,
            ParentState::Active
        );
        assert_eq!(queue.active_parent_id().as_deref(), Some("manual"));
        assert!(
            p1.task.yield_requested.is_cancelled(),
            "周期子任务 1 被要求让出"
        );
        assert!(
            p2.task.yield_requested.is_cancelled(),
            "周期子任务 2 被要求让出"
        );
        assert!(queue.try_dispatch(1010).is_none(), "暂无空闲槽");

        let yielded1 = queue.finish(
            &p1.task.task_id,
            p1.task.generation,
            report_for(
                &p1,
                TaskDisposition::Yielded,
                TaskStats::default(),
                Vec::new(),
            ),
            1011,
        );
        assert!(yielded1.applied);
        assert!(yielded1.parent_ready.is_none());
        let periodic_snap = queue
            .parent_snapshot("periodic", 1011)
            .expect("周期父运行存在");
        for child in &periodic_snap.children {
            if child.slot == p1_slot {
                assert_eq!(
                    child.state,
                    ChildTaskState::Pending,
                    "让出子任务回到 Pending"
                );
            } else if child.slot == p2_slot {
                assert_eq!(child.state, ChildTaskState::Running);
            }
        }
        let manual_task = queue.try_dispatch(1011).expect("手动子任务获得空槽");
        assert_eq!(manual_task.task.parent_run_id.as_deref(), Some("manual"));
        assert_eq!(manual_task.task.slot, p1_slot);

        let yielded2 = queue.finish(
            &p2.task.task_id,
            p2.task.generation,
            report_for(
                &p2,
                TaskDisposition::Yielded,
                TaskStats::default(),
                Vec::new(),
            ),
            1012,
        );
        assert!(yielded2.applied);
        assert_eq!(
            queue
                .parent_snapshot("periodic", 1012)
                .expect("周期父运行存在")
                .state,
            ParentState::Paused,
            "手动未结束前周期仍暂停"
        );

        let done = queue.finish(
            &manual_task.task.task_id,
            manual_task.task.generation,
            report_for(
                &manual_task,
                TaskDisposition::Done,
                stats_with_tested(1),
                Vec::new(),
            ),
            1013,
        );
        assert!(done.applied);
        assert_eq!(done.parent_ready.as_deref(), Some("manual"));
        assert!(queue.finish_parent("manual", ParentState::Done, stats_with_tested(1), 1020));

        let periodic_snap = queue
            .parent_snapshot("periodic", 1020)
            .expect("周期父运行存在");
        assert_eq!(periodic_snap.state, ParentState::Active);
        assert_eq!(
            queue
                .parent_snapshot("manual", 1020)
                .expect("手动父运行存在")
                .state,
            ParentState::Done
        );
        assert_eq!(queue.active_parent_id().as_deref(), Some("periodic"));

        let resumed1 = queue.try_dispatch(1020).expect("恢复子任务 1");
        let resumed2 = queue.try_dispatch(1020).expect("恢复子任务 2");
        assert_eq!(resumed1.task.parent_run_id.as_deref(), Some("periodic"));
        assert_eq!(resumed2.task.parent_run_id.as_deref(), Some("periodic"));
        assert_ne!(resumed1.task.task_id, p1.task.task_id);
        assert_ne!(resumed2.task.task_id, p2.task.task_id);
    }

    #[test]
    fn queued_manual_same_scope_replaces_old_request() {
        let queue = QualityQueue::new();
        let s1 = source("s1");
        let s2 = source("s2");
        let s3 = source("s3");
        let active = detect_parent(
            "m-active",
            ParentKind::Manual,
            RunScope::Source("s1".to_string()),
            RunTrigger::Manual,
            std::slice::from_ref(&s1),
            1000,
        );
        queue.register_parent(active, vec![s1.clone()], 1000);

        let old = detect_parent(
            "m-old",
            ParentKind::Manual,
            RunScope::Group("g1".to_string()),
            RunTrigger::Manual,
            std::slice::from_ref(&s2),
            1001,
        );
        assert_eq!(
            queue.register_parent(old, vec![s2.clone()], 1001),
            ParentEnqueueOutcome::Queued {
                run_id: "m-old".to_string()
            }
        );
        let new = detect_parent(
            "m-new",
            ParentKind::Manual,
            RunScope::Group("g1".to_string()),
            RunTrigger::Manual,
            std::slice::from_ref(&s2),
            1002,
        );
        assert_eq!(
            queue.register_parent(new, vec![s2.clone()], 1002),
            ParentEnqueueOutcome::ReplacedQueued {
                old_run_id: "m-old".to_string(),
                run_id: "m-new".to_string()
            }
        );
        assert_eq!(
            queue
                .parent_snapshot("m-old", 1002)
                .expect("旧运行仍可查")
                .state,
            ParentState::Cancelled
        );
        let snap_new = queue.parent_snapshot("m-new", 1002).expect("新运行存在");
        assert_eq!(snap_new.state, ParentState::Queued);
        assert_eq!(snap_new.queue_position, 1);

        let other = detect_parent(
            "m-other",
            ParentKind::Manual,
            RunScope::Source("s3".to_string()),
            RunTrigger::Manual,
            std::slice::from_ref(&s3),
            1003,
        );
        assert_eq!(
            queue.register_parent(other, vec![s3.clone()], 1003),
            ParentEnqueueOutcome::Queued {
                run_id: "m-other".to_string()
            }
        );
        let snap_new = queue.parent_snapshot("m-new", 1005).expect("新运行存在");
        assert_eq!(snap_new.state, ParentState::Queued);
        assert_eq!(snap_new.queued_secs, 3);
        assert_eq!(snap_new.queue_position, 1);
        let snap_other = queue
            .parent_snapshot("m-other", 1005)
            .expect("不同范围运行存在");
        assert_eq!(snap_other.state, ParentState::Queued);
        assert_eq!(snap_other.queue_position, 2);
        assert_eq!(
            queue
                .parent_snapshot("m-active", 1005)
                .expect("活动运行存在")
                .queue_position,
            0
        );
    }

    #[test]
    fn cancel_parent_cancels_only_children_not_admission_tasks() {
        let queue = QualityQueue::new();
        let s1 = source("s1");
        let sync = Task::admission_sync(s1.clone(), "s1", "inc", 1, None, false, 1000);
        queue.enqueue(sync.clone(), 1000);
        let running_sync = queue.try_dispatch(1000).expect("派发同步");
        assert_eq!(running_sync.task.task_id, sync.task_id);
        let retry = Task::admission_retry(s1.clone(), "s1", "inc", 1, 1000);
        queue.enqueue(retry.clone(), 1000);

        let manual = detect_parent(
            "m",
            ParentKind::Manual,
            RunScope::Source("s1".to_string()),
            RunTrigger::Manual,
            std::slice::from_ref(&s1),
            1010,
        );
        queue.register_parent(manual, vec![s1.clone()], 1010);
        assert!(
            running_sync.task.yield_requested.is_cancelled(),
            "手动父运行要求同步任务让出"
        );
        assert_eq!(queue.snapshot(1010).queued, 2, "子任务与重试排队");

        let cancelled = queue
            .cancel_parent(Some("m"), 1020)
            .expect("取消手动父运行");
        assert_eq!(cancelled, vec!["m".to_string()]);
        let snap = queue.parent_snapshot("m", 1020).expect("父运行存在");
        assert_eq!(snap.state, ParentState::Cancelled);
        assert_eq!(snap.children[0].state, ChildTaskState::Cancelled);
        assert!(
            !running_sync.task.cancel.is_cancelled(),
            "不取消运行中的 admission_sync"
        );
        let queue_snap = queue.snapshot(1020);
        assert_eq!(queue_snap.running, 1);
        assert_eq!(queue_snap.queued, 1, "只移除父运行子任务");
        assert_eq!(
            queue_snap.slots[0].queued_kinds,
            vec![TaskKind::AdmissionRetry]
        );
        assert!(queue.slot_busy(&s1));
        assert!(queue.try_dispatch(1020).is_none(), "槽仍由同步任务占用");
    }

    #[test]
    fn cancel_queued_manual_removes_it_without_touching_periodic() {
        let queue = QualityQueue::new();
        let s1 = source("s1");
        let s2 = source("s2");
        let periodic = detect_parent(
            "periodic",
            ParentKind::Periodic,
            RunScope::All,
            RunTrigger::Schedule,
            std::slice::from_ref(&s1),
            1000,
        );
        queue.register_parent(periodic, vec![s1.clone()], 1000);
        let m1 = detect_parent(
            "m1",
            ParentKind::Manual,
            RunScope::Source("s2".to_string()),
            RunTrigger::Manual,
            std::slice::from_ref(&s2),
            1001,
        );
        queue.register_parent(m1, vec![s2.clone()], 1001);
        assert_eq!(
            queue
                .parent_snapshot("periodic", 1001)
                .expect("周期父运行存在")
                .state,
            ParentState::Paused
        );
        let m2 = detect_parent(
            "m2",
            ParentKind::Manual,
            RunScope::Group("g1".to_string()),
            RunTrigger::Manual,
            std::slice::from_ref(&s2),
            1002,
        );
        assert_eq!(
            queue.register_parent(m2, vec![s2.clone()], 1002),
            ParentEnqueueOutcome::Queued {
                run_id: "m2".to_string()
            }
        );
        assert_eq!(
            queue
                .parent_snapshot("m2", 1002)
                .expect("排队手动存在")
                .queue_position,
            1
        );
        let m1_task = queue.try_dispatch(1002).expect("m1 子任务派发");
        assert_eq!(m1_task.task.parent_run_id.as_deref(), Some("m1"));
        queue.finish(
            &m1_task.task.task_id,
            m1_task.task.generation,
            report_for(
                &m1_task,
                TaskDisposition::Done,
                TaskStats::default(),
                Vec::new(),
            ),
            1003,
        );
        assert!(queue.finish_parent("m1", ParentState::Done, TaskStats::default(), 1010));
        assert_eq!(
            queue
                .parent_snapshot("periodic", 1010)
                .expect("周期父运行存在")
                .state,
            ParentState::Active,
            "手动结束后恢复周期父运行"
        );
        assert_eq!(
            queue
                .parent_snapshot("m2", 1010)
                .expect("排队手动存在")
                .state,
            ParentState::Queued
        );
        assert_eq!(
            queue
                .parent_snapshot("m2", 1010)
                .expect("排队手动存在")
                .queue_position,
            1
        );

        let cancelled = queue.cancel_parent(Some("m2"), 1020).expect("取消排队手动");
        assert_eq!(cancelled, vec!["m2".to_string()]);
        assert_eq!(
            queue
                .parent_snapshot("m2", 1020)
                .expect("排队手动存在")
                .state,
            ParentState::Cancelled
        );
        assert_eq!(
            queue
                .parent_snapshot("periodic", 1020)
                .expect("周期父运行存在")
                .state,
            ParentState::Active
        );
        assert_eq!(queue.active_parent_id().as_deref(), Some("periodic"));
        let periodic_task = queue.try_dispatch(1020).expect("周期子任务仍在");
        assert_eq!(
            periodic_task.task.parent_run_id.as_deref(),
            Some("periodic")
        );
    }

    #[tokio::test]
    async fn manual_parent_yields_running_admission_sync() {
        let queue = QualityQueue::new();
        let s1 = source("s1");
        let sync = Task::admission_sync(s1.clone(), "s1", "inc", 1, None, false, 1000);
        queue.enqueue(sync.clone(), 1000);
        let running = queue.try_dispatch(1000).expect("同步任务运行");
        assert_eq!(running.task.task_id, sync.task_id);

        let manual = detect_parent(
            "manual",
            ParentKind::Manual,
            RunScope::Source("s1".to_string()),
            RunTrigger::Manual,
            std::slice::from_ref(&s1),
            1010,
        );
        assert_eq!(
            queue.register_parent(manual, vec![s1.clone()], 1010),
            ParentEnqueueOutcome::Queued {
                run_id: "manual".to_string()
            }
        );
        assert!(
            running.task.yield_requested.is_cancelled(),
            "同步任务收到让出请求"
        );
        assert!(!running.task.cancel.is_cancelled());
        assert!(queue.try_dispatch(1010).is_none(), "旧批次仍占用槽");

        let yielded = queue.finish(
            &running.task.task_id,
            running.task.generation,
            report_for(
                &running,
                TaskDisposition::Yielded,
                TaskStats::default(),
                Vec::new(),
            ),
            1011,
        );
        assert!(yielded.applied);
        assert!(yielded.parent_ready.is_none());

        let retry = Task::admission_retry(s1.clone(), "s1", "inc", 1, 1011);
        queue.enqueue(retry.clone(), 1011);
        let manual_task = queue.try_dispatch(1011).expect("手动子任务先于重试");
        assert_eq!(manual_task.task.parent_run_id.as_deref(), Some("manual"));
        assert_eq!(manual_task.task.kind, TaskKind::Detect);
        assert_eq!(manual_task.task.slot, s1);
        queue.finish(
            &manual_task.task.task_id,
            manual_task.task.generation,
            report_for(
                &manual_task,
                TaskDisposition::Done,
                TaskStats::default(),
                Vec::new(),
            ),
            1012,
        );
        let retry_task = queue.try_dispatch(1012).expect("重试任务随后派发");
        assert_eq!(retry_task.task.task_id, retry.task_id);
    }

    #[tokio::test]
    async fn enqueue_higher_priority_yields_running_admission_retry() {
        let queue = QualityQueue::new();
        let s1 = source("s1");
        let retry = Task::admission_retry(s1.clone(), "s1", "inc", 1, 1000);
        queue.enqueue(retry.clone(), 1000);
        let running = queue.try_dispatch(1000).expect("重试任务运行");
        assert_eq!(running.task.task_id, retry.task_id);
        assert!(!running.task.yield_requested.is_cancelled());

        let sync = Task::admission_sync(s1.clone(), "s1", "inc", 1, None, false, 1001);
        queue.enqueue(sync, 1001);
        assert!(
            running.task.yield_requested.is_cancelled(),
            "排队准入同步优先级高于运行准入重试"
        );
        assert!(!running.task.cancel.is_cancelled());
    }

    #[tokio::test]
    async fn admission_sync_ignores_lower_priority_enqueues() {
        let queue = QualityQueue::new();
        let s1 = source("s1");
        let sync = Task::admission_sync(s1.clone(), "s1", "inc", 1, None, false, 1000);
        queue.enqueue(sync.clone(), 1000);
        let running = queue.try_dispatch(1000).expect("同步任务运行");

        let retry = Task::admission_retry(s1.clone(), "s1", "inc", 1, 1001);
        queue.enqueue(retry, 1001);
        assert!(
            !running.task.yield_requested.is_cancelled(),
            "准入重试不得让运行中准入同步让出"
        );

        let detect = Task::detect(
            s1.clone(),
            RunScope::Source("s1".into()),
            "run-periodic",
            "parent-periodic",
            "inc",
            1,
            TaskTrigger::Periodic,
        );
        queue.enqueue(detect, 1001);
        assert!(
            !running.task.yield_requested.is_cancelled(),
            "周期检测不得让运行中准入同步让出"
        );
    }

    #[tokio::test]
    async fn aged_admission_retry_still_yields_to_fresh_periodic_detect() {
        let queue = QualityQueue::new();
        let s1 = source("s1");
        let retry = Task::admission_retry(s1.clone(), "s1", "inc", 1, 100);
        queue.enqueue(retry.clone(), 100);
        let running = queue.try_dispatch(100).expect("重试任务运行");
        let now = 100 + AGING_AFTER_SECS + 10;
        let detect = Task::detect(
            s1.clone(),
            RunScope::Source("s1".into()),
            "run-fresh",
            "parent-fresh",
            "inc",
            1,
            TaskTrigger::Periodic,
        );
        queue.enqueue(detect, now);
        assert!(
            running.task.yield_requested.is_cancelled(),
            "老化只提升排队任务，运行重试仍低于新周期检测"
        );
    }

    #[tokio::test]
    async fn periodic_parent_yields_running_admission_retry_but_not_sync() {
        let queue = QualityQueue::new();
        let s1 = source("s1");
        let retry = Task::admission_retry(s1.clone(), "s1", "inc", 1, 1000);
        queue.enqueue(retry.clone(), 1000);
        let running_retry = queue.try_dispatch(1000).expect("重试任务运行");
        let periodic = detect_parent(
            "periodic-retry",
            ParentKind::Periodic,
            RunScope::Source("s1".into()),
            RunTrigger::Schedule,
            std::slice::from_ref(&s1),
            1010,
        );
        assert_eq!(
            queue.register_parent(periodic, vec![s1.clone()], 1010),
            ParentEnqueueOutcome::Queued {
                run_id: "periodic-retry".to_string()
            }
        );
        assert!(
            running_retry.task.yield_requested.is_cancelled(),
            "周期父运行检测子任务优先级高于运行准入重试"
        );

        let queue = QualityQueue::new();
        let s1 = source("s1");
        let sync = Task::admission_sync(s1.clone(), "s1", "inc", 1, None, false, 1000);
        queue.enqueue(sync.clone(), 1000);
        let running_sync = queue.try_dispatch(1000).expect("同步任务运行");
        let periodic = detect_parent(
            "periodic-sync",
            ParentKind::Periodic,
            RunScope::Source("s1".into()),
            RunTrigger::Schedule,
            std::slice::from_ref(&s1),
            1010,
        );
        assert_eq!(
            queue.register_parent(periodic, vec![s1.clone()], 1010),
            ParentEnqueueOutcome::Queued {
                run_id: "periodic-sync".to_string()
            }
        );
        assert!(
            !running_sync.task.yield_requested.is_cancelled(),
            "周期检测不得让运行中准入同步让出"
        );
    }

    #[tokio::test]
    async fn manual_parent_yields_running_admission_retry() {
        let queue = QualityQueue::new();
        let s1 = source("s1");
        let retry = Task::admission_retry(s1.clone(), "s1", "inc", 1, 1000);
        queue.enqueue(retry.clone(), 1000);
        let running = queue.try_dispatch(1000).expect("重试任务运行");
        let manual = detect_parent(
            "manual-retry",
            ParentKind::Manual,
            RunScope::Source("s1".into()),
            RunTrigger::Manual,
            std::slice::from_ref(&s1),
            1010,
        );
        assert_eq!(
            queue.register_parent(manual, vec![s1.clone()], 1010),
            ParentEnqueueOutcome::Queued {
                run_id: "manual-retry".to_string()
            }
        );
        assert!(
            running.task.yield_requested.is_cancelled(),
            "手动父运行让运行准入重试让出"
        );
        assert!(!running.task.cancel.is_cancelled());
    }

    #[test]
    fn pause_stops_new_children_but_keeps_parent_active_until_yielded() {
        let queue = QualityQueue::new();
        let s1 = source("s1");
        let s2 = source("s2");
        let s3 = source("s3");
        let periodic = detect_parent(
            "periodic",
            ParentKind::Periodic,
            RunScope::All,
            RunTrigger::Schedule,
            &[s1.clone(), s2.clone()],
            1000,
        );
        queue.register_parent(periodic, vec![s1.clone(), s2.clone()], 1000);
        let running = queue.try_dispatch(1000).expect("一个周期子任务运行");
        let running_slot = running.task.slot.clone();

        let manual = detect_parent(
            "manual",
            ParentKind::Manual,
            RunScope::Source("s3".to_string()),
            RunTrigger::Manual,
            std::slice::from_ref(&s3),
            1010,
        );
        queue.register_parent(manual, vec![s3.clone()], 1010);

        let periodic_snap = queue
            .parent_snapshot("periodic", 1010)
            .expect("周期父运行存在");
        assert_eq!(periodic_snap.state, ParentState::Paused);
        assert!(running.task.yield_requested.is_cancelled());
        for child in &periodic_snap.children {
            if child.slot == running_slot {
                assert_eq!(child.state, ChildTaskState::Running);
            } else {
                assert_eq!(
                    child.state,
                    ChildTaskState::Pending,
                    "暂停后未派发子任务回到 Pending"
                );
            }
        }
        let manual_task = queue.try_dispatch(1010).expect("手动子任务派发");
        assert_eq!(manual_task.task.parent_run_id.as_deref(), Some("manual"));
        assert!(
            queue.try_dispatch(1010).is_none(),
            "暂停期间不派发新的周期子任务"
        );

        let yielded = queue.finish(
            &running.task.task_id,
            running.task.generation,
            report_for(
                &running,
                TaskDisposition::Yielded,
                TaskStats::default(),
                Vec::new(),
            ),
            1011,
        );
        assert!(yielded.applied);
        let periodic_snap = queue
            .parent_snapshot("periodic", 1011)
            .expect("周期父运行存在");
        assert_eq!(
            periodic_snap.state,
            ParentState::Paused,
            "仍等待手动父运行结束"
        );
        assert!(periodic_snap
            .children
            .iter()
            .all(|child| child.state == ChildTaskState::Pending));
        assert!(queue.try_dispatch(1011).is_none(), "让出后周期仍暂停");

        let manual_done = queue.finish(
            &manual_task.task.task_id,
            manual_task.task.generation,
            report_for(
                &manual_task,
                TaskDisposition::Done,
                TaskStats::default(),
                Vec::new(),
            ),
            1012,
        );
        assert_eq!(manual_done.parent_ready.as_deref(), Some("manual"));
        assert!(queue.finish_parent("manual", ParentState::Done, TaskStats::default(), 1020));
        assert_eq!(
            queue
                .parent_snapshot("periodic", 1020)
                .expect("周期父运行存在")
                .state,
            ParentState::Active
        );
        let resumed1 = queue.try_dispatch(1020).expect("恢复周期子任务 1");
        let resumed2 = queue.try_dispatch(1020).expect("恢复周期子任务 2");
        assert_eq!(resumed1.task.parent_run_id.as_deref(), Some("periodic"));
        assert_eq!(resumed2.task.parent_run_id.as_deref(), Some("periodic"));
    }

    #[test]
    fn cancel_parent_none_cancels_only_active_manual() {
        let queue = QualityQueue::new();
        let s1 = source("s1");
        let s2 = source("s2");
        let periodic = detect_parent(
            "periodic",
            ParentKind::Periodic,
            RunScope::All,
            RunTrigger::Schedule,
            std::slice::from_ref(&s1),
            1000,
        );
        queue.register_parent(periodic, vec![s1.clone()], 1000);
        assert_eq!(
            queue.cancel_parent(None, 1001),
            None,
            "活动周期父运行不被取消"
        );
        assert_eq!(
            queue
                .parent_snapshot("periodic", 1001)
                .expect("周期父运行存在")
                .state,
            ParentState::Active
        );

        let manual = detect_parent(
            "manual",
            ParentKind::Manual,
            RunScope::Source("s2".to_string()),
            RunTrigger::Manual,
            std::slice::from_ref(&s2),
            1002,
        );
        queue.register_parent(manual, vec![s2.clone()], 1002);
        assert_eq!(
            queue
                .parent_snapshot("periodic", 1002)
                .expect("周期父运行存在")
                .state,
            ParentState::Paused
        );
        let cancelled = queue.cancel_parent(None, 1003).expect("取消活动手动父运行");
        assert_eq!(cancelled, vec!["manual".to_string()]);
        assert_eq!(
            queue
                .parent_snapshot("manual", 1003)
                .expect("手动父运行存在")
                .state,
            ParentState::Cancelled
        );
        assert_eq!(
            queue
                .parent_snapshot("periodic", 1003)
                .expect("周期父运行存在")
                .state,
            ParentState::Active,
            "取消手动后恢复周期"
        );
    }

    #[test]
    fn parent_snapshot_queued_secs_freezes_after_start() {
        let queue = QualityQueue::new();
        let s1 = source("s1");
        let s2 = source("s2");
        let active = detect_parent(
            "m-active",
            ParentKind::Manual,
            RunScope::Source("s1".to_string()),
            RunTrigger::Manual,
            std::slice::from_ref(&s1),
            1000,
        );
        queue.register_parent(active, vec![s1.clone()], 1000);
        let active_snap = queue
            .parent_snapshot("m-active", 1005)
            .expect("活动父运行存在");
        assert_eq!(active_snap.queued_secs, 0, "立即激活等待时长为 0");

        let queued = detect_parent(
            "m-queued",
            ParentKind::Manual,
            RunScope::Source("s2".to_string()),
            RunTrigger::Manual,
            std::slice::from_ref(&s2),
            1001,
        );
        queue.register_parent(queued, vec![s2.clone()], 1001);
        let queued_snap = queue
            .parent_snapshot("m-queued", 1010)
            .expect("排队父运行存在");
        assert_eq!(queued_snap.queued_secs, 9);

        assert!(queue.finish_parent("m-active", ParentState::Done, TaskStats::default(), 1020));
        let started_snap = queue
            .parent_snapshot("m-queued", 1100)
            .expect("启动父运行存在");
        assert_eq!(started_snap.state, ParentState::Active);
        assert_eq!(
            started_snap.queued_secs, 19,
            "启动后固定为 started_at - created_at"
        );
    }

    #[test]
    fn prune_terminal_runs_keeps_recent_and_last_64() {
        let queue = QualityQueue::new();
        let now = 100_000;
        for index in 0..66 {
            let run_id = format!("t-{index}");
            let parent = detect_parent(
                &run_id,
                ParentKind::Periodic,
                RunScope::All,
                RunTrigger::Schedule,
                &[],
                now - 10_000,
            );
            queue.register_parent(parent, Vec::new(), now - 10_000);
            assert!(queue.finish_parent(
                &run_id,
                ParentState::Done,
                TaskStats::default(),
                now - 10_000 + index,
            ));
        }
        let active = detect_parent(
            "active",
            ParentKind::Periodic,
            RunScope::All,
            RunTrigger::Schedule,
            &[],
            now,
        );
        queue.register_parent(active, Vec::new(), now);

        assert_eq!(queue.prune_terminal_runs(now), 2, "只删除最旧 2 个超期终态");
        assert!(queue.parent_snapshot("t-0", now).is_none());
        assert!(queue.parent_snapshot("t-1", now).is_none());
        assert!(queue.parent_snapshot("t-2", now).is_some());
        assert_eq!(
            queue
                .parent_snapshot("active", now)
                .expect("活动父运行存在")
                .state,
            ParentState::Active,
            "非终态父运行不裁剪"
        );
    }

    #[test]
    fn clear_all_cancels_long_running_parent_with_finished_at() {
        let queue = QualityQueue::new();
        let now = crate::schedule::now_epoch();
        let old = now - 7_200;
        for index in 0..TERMINAL_RUN_RETENTION_COUNT {
            let run_id = format!("done-{index}");
            let parent = detect_parent(
                &run_id,
                ParentKind::Periodic,
                RunScope::All,
                RunTrigger::Schedule,
                &[],
                now - 10_000,
            );
            queue.register_parent(parent, Vec::new(), now - 10_000);
            assert!(queue.finish_parent(
                &run_id,
                ParentState::Done,
                TaskStats::default(),
                now - 100 + index as i64,
            ));
        }
        let slot = source("s1");
        let long_running = detect_parent(
            "long-running",
            ParentKind::Periodic,
            RunScope::All,
            RunTrigger::Schedule,
            std::slice::from_ref(&slot),
            old,
        );
        queue.register_parent(long_running, vec![slot.clone()], old);
        assert!(
            queue.try_dispatch(old).is_some(),
            "长运行父运行的子任务已派发"
        );
        let affected = queue.clear_all();
        assert!(affected >= 1);
        let snapshot = queue
            .parent_snapshot("long-running", now + 1)
            .expect("长运行父运行存在");
        assert_eq!(snapshot.state, ParentState::Cancelled);
        let finished_at = snapshot.finished_at.expect("批量取消必须写入 finished_at");
        assert!(
            finished_at >= now,
            "finished_at 应为取消时间: {finished_at} < {now}"
        );
        assert_eq!(
            queue.prune_terminal_runs(now + 1),
            0,
            "刚批量取消的长运行父运行不得按 created_at 立即裁剪"
        );
        assert!(queue.parent_snapshot("long-running", now + 1).is_some());
    }

    #[test]
    fn parent_budget_is_shared_within_parent_and_isolated_across_parents() {
        let queue = QualityQueue::new();
        let mut config = Config::default();
        config.quality.max_channels_per_run = 4;
        config.quality.max_ffprobe_per_run = 3;
        config.quality.budget_mb_per_run = 1;
        config.quality.gate_time_budget_secs = 30;
        let s1 = source("s1");
        let s2 = source("s2");
        queue.register_parent(
            detect_parent(
                "run-1",
                ParentKind::Periodic,
                RunScope::All,
                RunTrigger::Schedule,
                std::slice::from_ref(&s1),
                1000,
            ),
            vec![s1],
            1000,
        );
        queue.register_parent(
            detect_parent(
                "run-2",
                ParentKind::Periodic,
                RunScope::All,
                RunTrigger::Schedule,
                std::slice::from_ref(&s2),
                1001,
            ),
            vec![s2],
            1001,
        );
        let first = queue.parent_budget("run-1", &config).expect("run-1 预算");
        let same = queue
            .parent_budget("run-1", &config)
            .expect("run-1 复用预算");
        assert!(Arc::ptr_eq(&first, &same), "同一父运行共享同一预算实例");
        assert_eq!(first.max_bytes, 1024 * 1024);
        assert_eq!(first.max_ffprobe, 3);
        assert_eq!(first.max_channels, 4);
        assert_eq!(first.started, same.started, "起始时间共享");
        assert_eq!(first.soft_deadline, same.soft_deadline, "软截止时间共享");
        assert_eq!(first.hard_deadline, same.hard_deadline, "硬截止时间共享");
        first.add_bytes(512);
        assert_eq!(same.spent_bytes.load(Ordering::SeqCst), 512, "字节计数共享");
        first.ffprobe_count.fetch_add(1, Ordering::SeqCst);
        assert_eq!(
            same.ffprobe_count.load(Ordering::SeqCst),
            1,
            "ffprobe 计数共享"
        );
        assert_eq!(first.reserve_channels(3), 3);
        assert_eq!(same.reserve_channels(3), 1, "频道预留跨子任务共享");
        assert_eq!(first.reserve_channels(1), 0);
        assert!(same.channels_exhausted());

        let other = queue.parent_budget("run-2", &config).expect("run-2 预算");
        assert!(!Arc::ptr_eq(&first, &other), "不同父运行不共享预算");
        assert_eq!(other.spent_bytes.load(Ordering::SeqCst), 0);
        assert_eq!(other.reserved_channels.load(Ordering::SeqCst), 0);
        assert!(
            queue.parent_budget("missing", &config).is_none(),
            "未注册父运行没有共享预算"
        );
    }

    #[test]
    fn parent_budget_cleans_up_on_terminal_replace_prune_and_clear() {
        let config = Config::default();
        let s1 = source("s1");

        let queue = QualityQueue::new();
        queue.register_parent(
            detect_parent(
                "finish",
                ParentKind::Periodic,
                RunScope::All,
                RunTrigger::Schedule,
                std::slice::from_ref(&s1),
                1000,
            ),
            vec![s1.clone()],
            1000,
        );
        let budget = queue.parent_budget("finish", &config).expect("预算");
        assert!(!budget.cancel.is_cancelled());
        assert!(queue.finish_parent("finish", ParentState::Done, TaskStats::default(), 1001));
        assert!(
            !lock_queue(&queue.inner)
                .parent_budgets
                .contains_key("finish"),
            "终态后必须清理父运行预算映射"
        );
        assert!(
            queue.parent_budget("finish", &config).is_none(),
            "终态后预算不可再取"
        );

        let queue = QualityQueue::new();
        queue.register_parent(
            detect_parent(
                "cancel",
                ParentKind::Periodic,
                RunScope::All,
                RunTrigger::Schedule,
                std::slice::from_ref(&s1),
                1000,
            ),
            vec![s1.clone()],
            1000,
        );
        let budget = queue.parent_budget("cancel", &config).expect("预算");
        assert_eq!(
            queue.cancel_parent(Some("cancel"), 1001),
            Some(vec!["cancel".to_string()])
        );
        assert!(budget.cancel.is_cancelled(), "父运行取消标志共享到预算");
        assert!(
            !lock_queue(&queue.inner)
                .parent_budgets
                .contains_key("cancel"),
            "取消后必须清理父运行预算映射"
        );
        assert!(
            queue.parent_budget("cancel", &config).is_none(),
            "取消后预算不可再取"
        );

        let queue = QualityQueue::new();
        let s2 = source("s2");
        queue.register_parent(
            detect_parent(
                "m1",
                ParentKind::Manual,
                RunScope::Source("s1".into()),
                RunTrigger::Manual,
                std::slice::from_ref(&s1),
                1000,
            ),
            vec![s1.clone()],
            1000,
        );
        queue.register_parent(
            detect_parent(
                "m-old",
                ParentKind::Manual,
                RunScope::Source("s2".into()),
                RunTrigger::Manual,
                std::slice::from_ref(&s2),
                1001,
            ),
            vec![s2.clone()],
            1001,
        );
        let old_budget = queue.parent_budget("m-old", &config).expect("排队预算");
        assert_eq!(
            queue.register_parent(
                detect_parent(
                    "m-new",
                    ParentKind::Manual,
                    RunScope::Source("s2".into()),
                    RunTrigger::Manual,
                    std::slice::from_ref(&s2),
                    1002,
                ),
                vec![s2.clone()],
                1002,
            ),
            ParentEnqueueOutcome::ReplacedQueued {
                old_run_id: "m-old".to_string(),
                run_id: "m-new".to_string(),
            }
        );
        assert!(old_budget.cancel.is_cancelled(), "被替换父运行预算取消");
        assert!(
            !lock_queue(&queue.inner)
                .parent_budgets
                .contains_key("m-old"),
            "被替换父运行必须清理预算映射"
        );
        assert!(queue.parent_budget("m-old", &config).is_none());
        assert!(queue.parent_budget("m-new", &config).is_some());
        assert!(
            lock_queue(&queue.inner)
                .parent_budgets
                .contains_key("m-new"),
            "新父运行可重新创建预算映射"
        );

        let queue = QualityQueue::new();
        let now = 100_000;
        for index in 0..65 {
            let run_id = format!("old-{index}");
            queue.register_parent(
                detect_parent(
                    &run_id,
                    ParentKind::Periodic,
                    RunScope::All,
                    RunTrigger::Schedule,
                    &[],
                    now - 10_000,
                ),
                Vec::new(),
                now - 10_000,
            );
            assert!(queue.finish_parent(
                &run_id,
                ParentState::Done,
                TaskStats::default(),
                now - 10_000 + index,
            ));
            let budget = Arc::new(TaskGroupBudget::from_config(
                &config,
                CancelFlag::new(),
                CancelFlag::new(),
            ));
            lock_queue(&queue.inner)
                .parent_budgets
                .insert(run_id, budget);
        }
        assert_eq!(queue.prune_terminal_runs(now), 1);
        let inner = lock_queue(&queue.inner);
        assert!(
            !inner.parent_budgets.contains_key("old-0"),
            "prune_terminal_runs 清理终态预算"
        );
        assert!(inner.parent_budgets.contains_key("old-64"));
        drop(inner);

        let queue = QualityQueue::new();
        queue.register_parent(
            detect_parent(
                "clear",
                ParentKind::Periodic,
                RunScope::All,
                RunTrigger::Schedule,
                std::slice::from_ref(&s1),
                now,
            ),
            vec![s1.clone()],
            now,
        );
        let budget = queue.parent_budget("clear", &config).expect("预算");
        assert!(queue.clear_all() >= 1);
        assert!(budget.cancel.is_cancelled());
        assert!(queue.parent_budget("clear", &config).is_none());
        assert!(lock_queue(&queue.inner).parent_budgets.is_empty());

        let queue = QualityQueue::new();
        queue.register_parent(
            detect_parent(
                "same",
                ParentKind::Periodic,
                RunScope::All,
                RunTrigger::Schedule,
                &[],
                2000,
            ),
            Vec::new(),
            2000,
        );
        let old_budget = queue.parent_budget("same", &config).expect("旧预算");
        assert!(lock_queue(&queue.inner).parent_budgets.contains_key("same"));
        queue.register_parent(
            detect_parent(
                "same",
                ParentKind::Periodic,
                RunScope::All,
                RunTrigger::Schedule,
                &[],
                2001,
            ),
            Vec::new(),
            2001,
        );
        assert!(
            !lock_queue(&queue.inner).parent_budgets.contains_key("same"),
            "同 run_id 重注册必须先清理旧预算映射"
        );
        let new_budget = queue
            .parent_budget("same", &config)
            .expect("重注册后新预算");
        assert!(
            !Arc::ptr_eq(&old_budget, &new_budget),
            "同 run_id 重注册后必须重新创建预算"
        );
        assert!(lock_queue(&queue.inner).parent_budgets.contains_key("same"));
    }
}

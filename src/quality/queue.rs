//! 质量任务队列：槽、任务键、优先级与正文预算。
//!
//! 设计见 `docs/superpowers/specs/2026-12-15-quality-task-queue-design.md` §6.5、§8.1。

use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, MutexGuard,
    },
};

use tokio::sync::Notify;

use super::state::RunScope;
use super::task_store::{GuardScope, StoredMeasurement};

/// 所有排队任务正文的总字节上限。
pub const MAX_QUEUED_BODY_BYTES: usize = 16 * 1024 * 1024;
/// 任务排队超过该秒数后提升一级优先级。
pub const AGING_AFTER_SECS: i64 = 300;

/// 槽键。同步源与手动频道各自成槽。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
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

fn scope_key(scope: &RunScope) -> String {
    format!("{scope:?}")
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
            scope: scope_key(&scope),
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

/// 队列内部状态。全部字段受同一把锁保护。
#[derive(Default)]
struct QueueInner {
    slots: HashMap<SlotKey, Slot>,
    last_dispatched_slot: Option<SlotKey>,
    next_seq: u64,
    queued_seq: HashMap<String, u64>,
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
        let mut task = task;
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
            let slot = inner.slots.entry(slot_key).or_default();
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
        enforce_body_budget(&mut inner);

        let outcome = if let Some(cancelled_task_id) = superseded_running {
            EnqueueOutcome::SupersededRunning { cancelled_task_id }
        } else if let Some(dropped_task_id) = dropped_queued {
            EnqueueOutcome::ReplacedQueued { dropped_task_id }
        } else {
            EnqueueOutcome::Queued
        };
        drop(inner);
        self.notify.notify_one();
        outcome
    }

    /// 尝试派发一个任务。返回最高有效优先级的排队任务。
    pub fn try_dispatch(&self, now: i64) -> Option<DispatchedTask> {
        let mut inner = lock_queue(&self.inner);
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
        Some(DispatchedTask { task })
    }

    /// 结束一个运行中的任务。按 task_id 与 generation 做 CAS。
    pub fn finish(
        &self,
        task_id: &str,
        generation: u64,
        _report: TaskReport,
        _now: i64,
    ) -> FinishOutcome {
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
            };
        };
        if running_generation != generation {
            return FinishOutcome {
                applied: false,
                slot: slot_key,
                parent_ready: None,
            };
        }
        let remove_slot = {
            let slot = inner.slots.get_mut(&slot_key).expect("运行任务所在槽存在");
            slot.running = None;
            slot.queued.is_empty()
        };
        if remove_slot {
            inner.slots.remove(&slot_key);
        }
        drop(inner);
        self.notify.notify_one();
        FinishOutcome {
            applied: true,
            slot: slot_key,
            parent_ready: None,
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
}

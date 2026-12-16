//! 质量任务 worker 池、全局探测运行时与任务执行入口。

use std::{
    collections::{HashMap, VecDeque},
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        Arc, Mutex, MutexGuard, Weak,
    },
    time::{Duration, Instant},
};

use arc_swap::ArcSwap;
use tokio::{
    sync::{mpsc, Notify, OwnedSemaphorePermit, Semaphore},
    task::{Id, JoinError, JoinSet},
};

use crate::{
    config::model::Config,
    quality::{
        admission::Candidate,
        gate::{self, CandidateOutcome, RunMemo},
        probe::{self, ProbeGates},
        queue::{
            CancelFlag, DispatchedTask, FinishOutcome, QualityQueue, Task, TaskDisposition,
            TaskReport, TaskStats,
        },
    },
    state::AppState,
};

/// 硬超时下限。软预算更大时以软预算为准。
const HARD_TIMEOUT_SECS: u64 = 600;

/// 配置变更的轮询间隔。用于后台调整 worker 数。
const WORKER_CONTROL_INTERVAL: Duration = Duration::from_millis(500);

/// 三个信号量组成的一套运行时快照。
struct SemaphoreSet {
    probes: Arc<Semaphore>,
    captures: Arc<Semaphore>,
    ffprobes: Arc<Semaphore>,
}

/// 按配置生成三个信号量。
fn build_semaphores(config: &Config) -> SemaphoreSet {
    let concurrency = usize::try_from(config.quality.concurrency)
        .unwrap_or(1)
        .clamp(1, 32);
    let sample_bytes = (config.quality.ffprobe_sample_kb as usize).saturating_mul(1024);
    let capture_permits = probe::capture_permits(concurrency, sample_bytes);
    let ffprobe_permits = usize::try_from(config.quality.probe_concurrency)
        .unwrap_or(1)
        .clamp(1, 4);
    SemaphoreSet {
        probes: Arc::new(Semaphore::new(concurrency)),
        captures: Arc::new(Semaphore::new(capture_permits)),
        ffprobes: Arc::new(Semaphore::new(ffprobe_permits)),
    }
}

/// 进程级探测运行时。整套信号量可按新配置原子重建。
pub struct ProbeRuntime {
    semaphores: ArcSwap<SemaphoreSet>,
}

impl ProbeRuntime {
    /// 按配置创建运行时。
    pub fn new(config: &Config) -> Self {
        Self {
            semaphores: ArcSwap::from_pointee(build_semaphores(config)),
        }
    }

    /// 按新配置重建全部信号量。在途许可仍属于旧信号量。
    pub fn reconfigure(&self, config: &Config) {
        self.semaphores.store(Arc::new(build_semaphores(config)));
    }

    /// 取得一个全局探测许可。
    pub async fn acquire_probe(&self) -> OwnedSemaphorePermit {
        let semaphore = self.probes_arc();
        semaphore
            .acquire_owned()
            .await
            .expect("全局探测信号量不关闭")
    }

    /// 当前探测信号量。
    fn probes_arc(&self) -> Arc<Semaphore> {
        self.semaphores.load_full().probes.clone()
    }

    /// 当前采集信号量。
    pub fn captures_arc(&self) -> Arc<Semaphore> {
        self.semaphores.load_full().captures.clone()
    }

    /// 当前 ffprobe 进程信号量。
    pub fn ffprobes_arc(&self) -> Arc<Semaphore> {
        self.semaphores.load_full().ffprobes.clone()
    }
}

/// 一个任务组共享的预算、时限与取消状态。
#[derive(Debug, Clone)]
pub struct TaskGroupBudget {
    pub cancel: CancelFlag,
    pub yield_requested: CancelFlag,
    pub started: Instant,
    pub soft_deadline: Option<Instant>,
    pub hard_deadline: Instant,
    pub ffprobe_count: Arc<AtomicU64>,
    pub max_ffprobe: u64,
    pub spent_bytes: Arc<AtomicU64>,
    pub max_bytes: u64,
    pub max_channels: usize,
}

impl TaskGroupBudget {
    /// 按配置构造任务组预算。
    pub fn from_config(config: &Config, cancel: CancelFlag, yield_requested: CancelFlag) -> Self {
        let started = Instant::now();
        let soft_secs = config.quality.gate_time_budget_secs;
        let soft_deadline = (soft_secs > 0).then(|| started + Duration::from_secs(soft_secs));
        let hard_deadline = started + Duration::from_secs(soft_secs.max(HARD_TIMEOUT_SECS));
        let max_bytes = config.quality.budget_mb_per_run.saturating_mul(1024 * 1024);
        let max_channels =
            usize::try_from(config.quality.max_channels_per_run).unwrap_or(usize::MAX);
        Self {
            cancel,
            yield_requested,
            started,
            soft_deadline,
            hard_deadline,
            ffprobe_count: Arc::new(AtomicU64::new(0)),
            max_ffprobe: config.quality.max_ffprobe_per_run,
            spent_bytes: Arc::new(AtomicU64::new(0)),
            max_bytes,
            max_channels,
        }
    }

    /// 硬超时是否已到。
    pub fn time_exceeded(&self) -> bool {
        Instant::now() >= self.hard_deadline
    }

    /// 软预算是否已到。
    pub fn soft_exceeded(&self) -> bool {
        self.soft_deadline
            .is_some_and(|deadline| Instant::now() >= deadline)
    }

    /// 字节预算是否已耗尽。
    pub fn byte_budget_exceeded(&self) -> bool {
        self.max_bytes > 0 && self.spent_bytes.load(Ordering::SeqCst) >= self.max_bytes
    }

    /// 累计已用字节数。
    pub fn add_bytes(&self, bytes: u64) {
        self.spent_bytes.fetch_add(bytes, Ordering::SeqCst);
    }
}

/// 一次探测请求。
#[derive(Debug, Clone)]
pub struct ProbeRequest {
    pub candidate: Candidate,
    pub config: Arc<Config>,
    pub resolve_upstream: bool,
    pub gates: ProbeGates,
    pub cancel: CancelFlag,
    pub yield_requested: CancelFlag,
    /// 任务级测量缓存。同任务的多个候选共享同一实例。
    pub memo: Arc<Mutex<RunMemo>>,
}

/// 单候选探测接口。
#[async_trait::async_trait]
pub trait Prober: Send + Sync {
    async fn probe(&self, state: &Arc<AppState>, request: ProbeRequest) -> CandidateOutcome;
}

/// 真实探测适配器。把请求转给门控探测函数。
pub struct RealProber;

#[async_trait::async_trait]
impl Prober for RealProber {
    async fn probe(&self, state: &Arc<AppState>, request: ProbeRequest) -> CandidateOutcome {
        gate::probe_candidate(
            state,
            request.config.as_ref(),
            &request.candidate,
            &request.memo,
            request.resolve_upstream,
            &request.gates,
        )
        .await
    }
}

/// 任务执行接口。
#[async_trait::async_trait]
pub trait TaskRunner: Send + Sync {
    async fn run(&self, dispatched: DispatchedTask) -> TaskReport;
    async fn after_finish(&self, _outcome: &FinishOutcome, _queue: &Arc<QualityQueue>) {}
}

/// worker 接收的命令。
enum WorkerCommand {
    Task(Box<DispatchedTask>),
    Shutdown,
}

/// worker 上报的事件。派发器据此把 worker 放回空闲队列。
enum WorkerEvent {
    Finished { worker_id: u64 },
}

/// 池内共享状态。
struct PoolShared {
    queue: Arc<QualityQueue>,
    runner: Arc<dyn TaskRunner>,
    desired: AtomicUsize,
    live: AtomicUsize,
    panics: AtomicU64,
    stopped: AtomicBool,
    /// 每个 worker 当前任务。用于 panic 后清理槽。
    current: Mutex<HashMap<u64, DispatchedTask>>,
    wake: Notify,
}

fn lock_current(
    current: &Mutex<HashMap<u64, DispatchedTask>>,
) -> MutexGuard<'_, HashMap<u64, DispatchedTask>> {
    current.lock().unwrap_or_else(|error| error.into_inner())
}

/// 构造失败报告。
fn failure_report(task: &Task, note: &str) -> TaskReport {
    TaskReport {
        task_id: task.task_id.clone(),
        generation: task.generation,
        disposition: TaskDisposition::Failed,
        stats: TaskStats::default(),
        samples: Vec::new(),
        note: Some(note.to_string()),
    }
}

/// 结束一个已派发但未能执行的任务，释放槽。
fn finish_failed_dispatch(shared: &PoolShared, dispatched: DispatchedTask, note: &str) {
    let task = dispatched.task;
    let report = failure_report(&task, note);
    let _ = shared.queue.finish(
        &task.task_id,
        task.generation,
        report,
        crate::schedule::now_epoch(),
    );
}

/// 一个 worker 的派发器侧状态。
struct WorkerEntry {
    tx: mpsc::UnboundedSender<WorkerCommand>,
    retiring: bool,
    busy: bool,
}

/// 派发器与监督器状态。
struct DispatcherState {
    join_set: JoinSet<u64>,
    join_workers: HashMap<Id, u64>,
    workers: HashMap<u64, WorkerEntry>,
    idle: VecDeque<u64>,
    events_tx: mpsc::UnboundedSender<WorkerEvent>,
    events_rx: mpsc::UnboundedReceiver<WorkerEvent>,
    next_worker_id: u64,
}

impl DispatcherState {
    fn new(
        events_tx: mpsc::UnboundedSender<WorkerEvent>,
        events_rx: mpsc::UnboundedReceiver<WorkerEvent>,
    ) -> Self {
        Self {
            join_set: JoinSet::new(),
            join_workers: HashMap::new(),
            workers: HashMap::new(),
            idle: VecDeque::new(),
            events_tx,
            events_rx,
            next_worker_id: 0,
        }
    }

    /// 新建一个 worker 任务，并标记为空闲。
    fn spawn_worker(&mut self, shared: &Arc<PoolShared>) {
        let worker_id = self.next_worker_id;
        self.next_worker_id = self.next_worker_id.wrapping_add(1);
        let (tx, rx) = mpsc::unbounded_channel();
        let worker_shared = shared.clone();
        let events = self.events_tx.clone();
        let handle = self
            .join_set
            .spawn(async move { worker_loop(worker_id, worker_shared, rx, events).await });
        self.join_workers.insert(handle.id(), worker_id);
        self.workers.insert(
            worker_id,
            WorkerEntry {
                tx,
                retiring: false,
                busy: false,
            },
        );
        self.idle.push_back(worker_id);
        shared.live.fetch_add(1, Ordering::SeqCst);
    }

    /// 目标数高于存活 worker 总数时补派 worker。退出中的 worker 也计入总数。
    fn ensure_workers(&mut self, shared: &Arc<PoolShared>) {
        let desired = shared.desired.load(Ordering::SeqCst);
        let live = self.workers.len();
        for _ in live..desired {
            self.spawn_worker(shared);
        }
    }

    /// 目标数低于存活非退出 worker 数时标记退出。先退空闲，再退忙碌。
    fn retire_excess(&mut self, shared: &Arc<PoolShared>) {
        let desired = shared.desired.load(Ordering::SeqCst);
        let active = self
            .workers
            .values()
            .filter(|entry| !entry.retiring)
            .count();
        let mut excess = active.saturating_sub(desired);
        if excess == 0 {
            return;
        }
        let mut selected = Vec::new();
        let idle: Vec<u64> = self.idle.iter().copied().collect();
        for worker_id in idle {
            if excess == 0 {
                break;
            }
            if self
                .workers
                .get(&worker_id)
                .is_some_and(|entry| !entry.retiring)
            {
                selected.push(worker_id);
                excess -= 1;
            }
        }
        if excess > 0 {
            let mut busy: Vec<u64> = self
                .workers
                .iter()
                .filter(|(_, entry)| !entry.retiring && entry.busy)
                .map(|(worker_id, _)| *worker_id)
                .collect();
            busy.sort_unstable();
            for worker_id in busy {
                if excess == 0 {
                    break;
                }
                selected.push(worker_id);
                excess -= 1;
            }
        }
        for worker_id in selected {
            self.idle.retain(|id| *id != worker_id);
            if let Some(entry) = self.workers.get_mut(&worker_id) {
                entry.retiring = true;
                let _ = entry.tx.send(WorkerCommand::Shutdown);
            }
        }
    }

    /// 给空闲 worker 派发任务。没有待派发任务或收到停止请求时停止。
    fn dispatch(&mut self, shared: &Arc<PoolShared>) {
        if shared.stopped.load(Ordering::SeqCst) {
            return;
        }
        while let Some(worker_id) = self.idle.pop_front() {
            if shared.stopped.load(Ordering::SeqCst) {
                break;
            }
            let eligible = self
                .workers
                .get(&worker_id)
                .is_some_and(|entry| !entry.retiring && !entry.busy);
            if !eligible {
                continue;
            }
            let Some(tx) = self.workers.get(&worker_id).map(|entry| entry.tx.clone()) else {
                continue;
            };
            let Some(dispatched) = shared.queue.try_dispatch(crate::schedule::now_epoch()) else {
                self.idle.push_front(worker_id);
                break;
            };
            lock_current(&shared.current).insert(worker_id, dispatched.clone());
            if tx.send(WorkerCommand::Task(Box::new(dispatched))).is_err() {
                let current = lock_current(&shared.current).remove(&worker_id);
                if let Some(dispatched) = current {
                    finish_failed_dispatch(shared, dispatched, "worker 通道已关闭");
                }
                if let Some(entry) = self.workers.get_mut(&worker_id) {
                    entry.retiring = true;
                    entry.busy = false;
                }
                continue;
            }
            if let Some(entry) = self.workers.get_mut(&worker_id) {
                entry.busy = true;
            }
        }
    }

    /// worker 完成当前任务。退出中的 worker 不回空闲队列。
    fn handle_finished(&mut self, worker_id: u64) {
        if let Some(entry) = self.workers.get_mut(&worker_id) {
            entry.busy = false;
            if !entry.retiring {
                self.idle.push_back(worker_id);
            }
        }
    }

    /// 移除一个已退出 worker。
    fn remove_worker(&mut self, shared: &Arc<PoolShared>, worker_id: u64) {
        self.workers.remove(&worker_id);
        self.idle.retain(|id| *id != worker_id);
        shared.live.fetch_sub(1, Ordering::SeqCst);
    }

    /// 停止派发并通知全部 worker 退出。忙碌 worker 完成当前任务后退出。
    fn begin_shutdown(&mut self) {
        self.idle.clear();
        for entry in self.workers.values_mut() {
            entry.retiring = true;
            let _ = entry.tx.send(WorkerCommand::Shutdown);
        }
    }

    /// 处理 join 结果。panic 时清理当前任务槽并补派 worker。
    fn handle_join(&mut self, shared: &Arc<PoolShared>, joined: Result<(Id, u64), JoinError>) {
        match joined {
            Ok((task_id, worker_id)) => {
                self.join_workers.remove(&task_id);
                self.remove_worker(shared, worker_id);
            }
            Err(error) => {
                let task_id = error.id();
                if let Some(worker_id) = self.join_workers.remove(&task_id) {
                    self.remove_worker(shared, worker_id);
                    if error.is_panic() {
                        shared.panics.fetch_add(1, Ordering::SeqCst);
                    }
                    let current = lock_current(&shared.current).remove(&worker_id);
                    if let Some(dispatched) = current {
                        finish_failed_dispatch(shared, dispatched, "worker 异常退出");
                    }
                }
            }
        }
        if !shared.stopped.load(Ordering::SeqCst) {
            self.retire_excess(shared);
            self.ensure_workers(shared);
        }
    }
}

/// worker 主循环。panic 直接展开到 JoinSet。
async fn worker_loop(
    worker_id: u64,
    shared: Arc<PoolShared>,
    mut rx: mpsc::UnboundedReceiver<WorkerCommand>,
    events: mpsc::UnboundedSender<WorkerEvent>,
) -> u64 {
    while let Some(command) = rx.recv().await {
        match command {
            WorkerCommand::Shutdown => break,
            WorkerCommand::Task(dispatched) => {
                let dispatched = *dispatched;
                let task = dispatched.task.clone();
                let report = shared.runner.run(dispatched).await;
                let outcome = shared.queue.finish(
                    &task.task_id,
                    task.generation,
                    report,
                    crate::schedule::now_epoch(),
                );
                lock_current(&shared.current).remove(&worker_id);
                shared.runner.after_finish(&outcome, &shared.queue).await;
                let _ = events.send(WorkerEvent::Finished { worker_id });
            }
        }
    }
    worker_id
}

/// select 的唤醒来源。
enum DispatcherWake {
    Control,
    Queue,
    Event(WorkerEvent),
    Join(Result<(Id, u64), JoinError>),
    Tick,
}

/// 派发器与监督器主循环。
async fn dispatcher_loop(shared: Arc<PoolShared>) {
    let (events_tx, events_rx) = mpsc::unbounded_channel();
    let mut state = DispatcherState::new(events_tx, events_rx);
    let mut shutdown_started = false;
    loop {
        if shared.stopped.load(Ordering::SeqCst) {
            if !shutdown_started {
                state.begin_shutdown();
                shutdown_started = true;
            }
            if state.workers.is_empty() {
                break;
            }
        } else {
            state.retire_excess(&shared);
            state.ensure_workers(&shared);
            state.dispatch(&shared);
        }
        let wake = tokio::select! {
            _ = shared.wake.notified() => DispatcherWake::Control,
            _ = shared.queue.notify().notified() => DispatcherWake::Queue,
            Some(event) = state.events_rx.recv() => DispatcherWake::Event(event),
            Some(joined) = state.join_set.join_next_with_id() => DispatcherWake::Join(joined),
            _ = tokio::time::sleep(Duration::from_secs(1)) => DispatcherWake::Tick,
        };
        match wake {
            DispatcherWake::Control | DispatcherWake::Queue | DispatcherWake::Tick => {}
            DispatcherWake::Event(WorkerEvent::Finished { worker_id }) => {
                state.handle_finished(worker_id);
            }
            DispatcherWake::Join(joined) => state.handle_join(&shared, joined),
        }
    }
}

/// 受监督的 worker 池。
pub struct WorkerPool {
    shared: Arc<PoolShared>,
}

impl WorkerPool {
    /// 启动指定数量的 worker。下限为 1，传 0 时启动 1 个 worker。
    pub fn start(queue: Arc<QualityQueue>, runner: Arc<dyn TaskRunner>, workers: usize) -> Self {
        let shared = Arc::new(PoolShared {
            queue,
            runner,
            desired: AtomicUsize::new(workers.max(1)),
            live: AtomicUsize::new(0),
            panics: AtomicU64::new(0),
            stopped: AtomicBool::new(false),
            current: Mutex::new(HashMap::new()),
            wake: Notify::new(),
        });
        let dispatch_shared = shared.clone();
        tokio::spawn(async move { dispatcher_loop(dispatch_shared).await });
        Self { shared }
    }

    /// 调整目标 worker 数。扩容立即生效；缩容在任务结束后退出。
    pub fn set_workers(&self, count: usize) {
        if self.shared.stopped.load(Ordering::SeqCst) {
            return;
        }
        self.shared.desired.store(count.max(1), Ordering::SeqCst);
        self.shared.wake.notify_one();
    }

    /// 当前存活 worker 数。
    pub fn current_workers(&self) -> usize {
        self.shared.live.load(Ordering::SeqCst)
    }

    /// 已捕获的 worker panic 次数。
    pub fn panics(&self) -> u64 {
        self.shared.panics.load(Ordering::SeqCst)
    }

    /// 停止派发新任务，并等待在途任务结束后退出全部 worker。
    pub fn stop(&self) {
        self.shared.stopped.store(true, Ordering::SeqCst);
        self.shared.wake.notify_one();
    }
}

impl Drop for WorkerPool {
    fn drop(&mut self) {
        self.stop();
    }
}

/// 真实任务执行器。调用 [`execute_task`]。
struct RealTaskRunner {
    state: Weak<AppState>,
}

#[async_trait::async_trait]
impl TaskRunner for RealTaskRunner {
    async fn run(&self, dispatched: DispatchedTask) -> TaskReport {
        let Some(state) = self.state.upgrade() else {
            let task = dispatched.task;
            return failure_report(&task, "状态已释放");
        };
        execute_task(&state, dispatched).await
    }
}

/// 有效 worker 数：min(worker_count, max(1, concurrency))。
fn effective_worker_count(config: &Config) -> usize {
    let configured = usize::try_from(config.quality.worker_count).unwrap_or(1);
    let concurrency = usize::try_from(config.quality.concurrency)
        .unwrap_or(1)
        .max(1);
    configured.min(concurrency)
}

/// 启动质量 worker 池与配置控制任务。重复调用只启动一次。
pub fn spawn_quality_workers(state: Arc<AppState>) {
    if state
        .quality_workers_started
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return;
    }
    let initial = effective_worker_count(&state.snapshot());
    let weak = Arc::downgrade(&state);
    let runner: Arc<dyn TaskRunner> = Arc::new(RealTaskRunner {
        state: weak.clone(),
    });
    let pool = Arc::new(WorkerPool::start(
        state.quality_queue.clone(),
        runner,
        initial,
    ));
    let mut last = initial;
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(WORKER_CONTROL_INTERVAL);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            interval.tick().await;
            let Some(state) = weak.upgrade() else {
                pool.stop();
                break;
            };
            let next = effective_worker_count(&state.snapshot());
            if next != last {
                pool.set_workers(next);
                last = next;
            }
        }
    });
}

/// 执行一个队列任务。本任务阶段返回占位失败报告。
pub async fn execute_task(_state: &Arc<AppState>, dispatched: DispatchedTask) -> TaskReport {
    let task = dispatched.task;
    TaskReport {
        task_id: task.task_id,
        generation: task.generation,
        disposition: TaskDisposition::Failed,
        stats: TaskStats::default(),
        samples: Vec::new(),
        note: Some("未实现".to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::quality::queue::{SlotKey, Task};
    use std::sync::atomic::AtomicUsize;

    fn source(id: &str) -> SlotKey {
        SlotKey::Source(id.to_string())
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

    #[tokio::test]
    async fn probe_runtime_reconfigure_applies_concurrency_and_capture_budget() {
        let mut config = Config::default();
        config.quality.concurrency = 2;
        config.quality.ffprobe_sample_kb = 4096;
        config.quality.probe_concurrency = 2;
        let runtime = ProbeRuntime::new(&config);
        assert_eq!(runtime.probes_arc().available_permits(), 2);
        assert_eq!(runtime.captures_arc().available_permits(), 2);
        assert_eq!(runtime.ffprobes_arc().available_permits(), 2);

        let old_probe = runtime.acquire_probe().await;
        let old_capture = runtime
            .captures_arc()
            .acquire_owned()
            .await
            .expect("旧采集许可");
        assert_eq!(runtime.probes_arc().available_permits(), 1);

        config.quality.concurrency = 1;
        config.quality.probe_concurrency = 1;
        runtime.reconfigure(&config);
        assert_eq!(runtime.probes_arc().available_permits(), 1);
        assert_eq!(runtime.captures_arc().available_permits(), 1);
        assert_eq!(runtime.ffprobes_arc().available_permits(), 1);

        let new_probe = runtime.acquire_probe().await;
        let new_capture = runtime
            .captures_arc()
            .acquire_owned()
            .await
            .expect("新采集许可");
        assert_eq!(runtime.probes_arc().available_permits(), 0);
        assert!(runtime.probes_arc().try_acquire_owned().is_err());
        drop(old_probe);
        drop(old_capture);
        assert_eq!(
            runtime.probes_arc().available_permits(),
            0,
            "旧许可释放不得归还新信号量"
        );
        assert_eq!(
            runtime.captures_arc().available_permits(),
            0,
            "旧采集许可释放不得归还新信号量"
        );
        drop(new_probe);
        drop(new_capture);
        assert_eq!(runtime.probes_arc().available_permits(), 1);
        assert_eq!(runtime.captures_arc().available_permits(), 1);
    }

    #[tokio::test]
    async fn probe_runtime_capture_budget_uses_ffprobe_sample_kb() {
        let mut config = Config::default();
        config.quality.concurrency = 8;
        config.quality.ffprobe_sample_kb = 2048;
        config.quality.sample_bytes_kb = 4096;
        let runtime = ProbeRuntime::new(&config);
        assert_eq!(runtime.probes_arc().available_permits(), 8);
        assert_eq!(
            runtime.captures_arc().available_permits(),
            4,
            "8 MiB 采样预算按 2 MiB 的 ffprobe 样本容量折算为 4 个许可"
        );
    }

    fn approx_secs(duration: Duration, expected: u64) -> bool {
        duration >= Duration::from_secs(expected)
            && duration <= Duration::from_secs(expected) + Duration::from_millis(5)
    }

    #[test]
    fn task_group_budget_computes_hard_and_soft_deadlines() {
        let mut config = Config::default();
        config.quality.gate_time_budget_secs = 0;
        config.quality.max_ffprobe_per_run = 5;
        config.quality.budget_mb_per_run = 2;
        config.quality.max_channels_per_run = 7;
        let budget = TaskGroupBudget::from_config(&config, CancelFlag::new(), CancelFlag::new());
        assert!(budget.soft_deadline.is_none());
        assert!(approx_secs(
            budget.hard_deadline.duration_since(budget.started),
            600
        ));
        assert_eq!(budget.max_ffprobe, 5);
        assert_eq!(budget.max_bytes, 2 * 1024 * 1024);
        assert_eq!(budget.max_channels, 7);
        assert!(!budget.byte_budget_exceeded());
        budget.add_bytes(1024 * 1024);
        assert!(!budget.byte_budget_exceeded());
        budget.add_bytes(1024 * 1024);
        assert!(budget.byte_budget_exceeded());

        config.quality.gate_time_budget_secs = 900;
        let budget = TaskGroupBudget::from_config(&config, CancelFlag::new(), CancelFlag::new());
        assert!(approx_secs(
            budget
                .soft_deadline
                .expect("软截止时间")
                .duration_since(budget.started),
            900
        ));
        assert!(approx_secs(
            budget.hard_deadline.duration_since(budget.started),
            900
        ));

        config.quality.gate_time_budget_secs = 120;
        config.quality.budget_mb_per_run = 0;
        let mut budget =
            TaskGroupBudget::from_config(&config, CancelFlag::new(), CancelFlag::new());
        assert!(approx_secs(
            budget
                .soft_deadline
                .expect("软截止时间")
                .duration_since(budget.started),
            120
        ));
        assert!(approx_secs(
            budget.hard_deadline.duration_since(budget.started),
            600
        ));
        budget.add_bytes(u64::MAX);
        assert!(!budget.byte_budget_exceeded(), "0 表示不限字节");
        budget.hard_deadline = Instant::now() - Duration::from_secs(1);
        assert!(budget.time_exceeded());
        budget.soft_deadline = Some(Instant::now() - Duration::from_secs(1));
        assert!(budget.soft_exceeded());
    }

    enum Behavior {
        DoneAfter(Duration),
        PanicOnce,
        Block {
            started: Arc<Notify>,
            release: Arc<Notify>,
        },
        BlockAll {
            started: Arc<AtomicUsize>,
            release: Arc<tokio::sync::Semaphore>,
        },
    }

    struct TestRunner {
        calls: Arc<AtomicUsize>,
        behavior: Behavior,
    }

    #[async_trait::async_trait]
    impl TaskRunner for TestRunner {
        async fn run(&self, dispatched: DispatchedTask) -> TaskReport {
            let call = self.calls.fetch_add(1, Ordering::SeqCst);
            let task = dispatched.task;
            match &self.behavior {
                Behavior::DoneAfter(delay) => {
                    tokio::time::sleep(*delay).await;
                    done_report(&task)
                }
                Behavior::PanicOnce => {
                    if call == 0 {
                        panic!("测试 worker 崩溃");
                    }
                    done_report(&task)
                }
                Behavior::Block { started, release } => {
                    started.notify_one();
                    release.notified().await;
                    done_report(&task)
                }
                Behavior::BlockAll { started, release } => {
                    started.fetch_add(1, Ordering::SeqCst);
                    let _permit = release.acquire().await.expect("释放许可");
                    done_report(&task)
                }
            }
        }
    }

    async fn wait_until(mut check: impl FnMut() -> bool) {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if check() {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("等待条件超时");
    }

    #[tokio::test]
    async fn worker_pool_runs_task_and_finishes_slot() {
        let queue = Arc::new(QualityQueue::new());
        let calls = Arc::new(AtomicUsize::new(0));
        let runner = Arc::new(TestRunner {
            calls: calls.clone(),
            behavior: Behavior::DoneAfter(Duration::from_millis(20)),
        });
        let task = Task::admission_sync(source("s1"), "s1", "inc", 1, None, false, 1000);
        queue.enqueue(task, 1000);
        let pool = WorkerPool::start(queue.clone(), runner, 1);
        wait_until(|| {
            let snap = queue.snapshot(0);
            snap.running == 0 && snap.queued == 0 && calls.load(Ordering::SeqCst) == 1
        })
        .await;
        pool.stop();
    }

    #[tokio::test]
    async fn worker_panic_is_isolated_and_worker_respawned() {
        let queue = Arc::new(QualityQueue::new());
        let calls = Arc::new(AtomicUsize::new(0));
        let runner = Arc::new(TestRunner {
            calls: calls.clone(),
            behavior: Behavior::PanicOnce,
        });
        let slot = source("s1");
        let sync = Task::admission_sync(slot.clone(), "s1", "inc", 1, None, false, 1000);
        let retry = Task::admission_retry(slot.clone(), "s1", "inc", 1, 1000);
        queue.enqueue(sync, 1000);
        queue.enqueue(retry, 1000);
        let pool = WorkerPool::start(queue.clone(), runner, 1);
        wait_until(|| {
            let snap = queue.snapshot(0);
            snap.running == 0
                && snap.queued == 0
                && calls.load(Ordering::SeqCst) == 2
                && pool.panics() == 1
                && pool.current_workers() == 1
        })
        .await;
        assert!(!queue.slot_busy(&slot), "崩溃后槽必须释放");
        pool.stop();
    }

    #[tokio::test]
    async fn worker_shrink_waits_current_task_and_expands_immediately() {
        let queue = Arc::new(QualityQueue::new());
        let calls = Arc::new(AtomicUsize::new(0));
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let runner = Arc::new(TestRunner {
            calls: calls.clone(),
            behavior: Behavior::Block {
                started: started.clone(),
                release: release.clone(),
            },
        });
        let slot = source("s1");
        let task = Task::admission_sync(slot.clone(), "s1", "inc", 1, None, false, 1000);
        queue.enqueue(task, 1000);
        let pool = WorkerPool::start(queue.clone(), runner, 1);
        tokio::time::timeout(Duration::from_secs(5), started.notified())
            .await
            .expect("任务开始");

        pool.set_workers(2);
        wait_until(|| pool.current_workers() == 2).await;

        pool.set_workers(1);
        release.notify_one();
        wait_until(|| {
            pool.current_workers() == 1
                && queue.snapshot(0).running == 0
                && queue.snapshot(0).queued == 0
                && calls.load(Ordering::SeqCst) == 1
        })
        .await;
        assert!(!queue.slot_busy(&slot));
        pool.stop();
    }

    #[tokio::test]
    async fn worker_shrink_retires_busy_worker_after_current_task() {
        let queue = Arc::new(QualityQueue::new());
        let calls = Arc::new(AtomicUsize::new(0));
        let started = Arc::new(AtomicUsize::new(0));
        let release = Arc::new(tokio::sync::Semaphore::new(0));
        let runner = Arc::new(TestRunner {
            calls: calls.clone(),
            behavior: Behavior::BlockAll {
                started: started.clone(),
                release: release.clone(),
            },
        });
        let slot1 = source("s1");
        let slot2 = source("s2");
        queue.enqueue(
            Task::admission_sync(slot1.clone(), "s1", "inc", 1, None, false, 1000),
            1000,
        );
        queue.enqueue(
            Task::admission_sync(slot2.clone(), "s2", "inc", 1, None, false, 1000),
            1000,
        );
        let pool = WorkerPool::start(queue.clone(), runner, 2);
        wait_until(|| started.load(Ordering::SeqCst) == 2 && pool.current_workers() == 2).await;

        pool.set_workers(1);
        release.add_permits(2);
        wait_until(|| {
            let snap = queue.snapshot(0);
            snap.running == 0
                && snap.queued == 0
                && calls.load(Ordering::SeqCst) == 2
                && pool.current_workers() == 1
        })
        .await;
        assert!(
            !queue.slot_busy(&slot1),
            "被缩容 worker 必须完成当前任务后退出"
        );
        assert!(!queue.slot_busy(&slot2));
        pool.stop();
    }

    #[tokio::test]
    async fn worker_stop_finishes_inflight_task_and_drains_workers() {
        let queue = Arc::new(QualityQueue::new());
        let calls = Arc::new(AtomicUsize::new(0));
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let runner = Arc::new(TestRunner {
            calls: calls.clone(),
            behavior: Behavior::Block {
                started: started.clone(),
                release: release.clone(),
            },
        });
        let slot1 = source("s1");
        let slot2 = source("s2");
        queue.enqueue(
            Task::admission_sync(slot1.clone(), "s1", "inc", 1, None, false, 1000),
            1000,
        );
        queue.enqueue(
            Task::admission_sync(slot2.clone(), "s2", "inc", 1, None, false, 1000),
            1000,
        );
        let pool = WorkerPool::start(queue.clone(), runner, 1);
        tokio::time::timeout(Duration::from_secs(5), started.notified())
            .await
            .expect("任务开始");
        assert_eq!(queue.snapshot(0).queued, 1);

        pool.stop();
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(pool.current_workers(), 1, "stop 不得提前清零存活数");
        assert_eq!(queue.snapshot(0).running, 1, "stop 不得中止在途任务");

        release.notify_one();
        wait_until(|| {
            pool.current_workers() == 0
                && !queue.slot_busy(&slot1)
                && queue.snapshot(0).running == 0
        })
        .await;
        let snap = queue.snapshot(0);
        assert_eq!(snap.queued, 1, "stop 后不得派发新任务");
        assert!(queue.slot_busy(&slot2));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }
}

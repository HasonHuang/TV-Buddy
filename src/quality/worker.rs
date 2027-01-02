//! 质量任务 worker 池、全局探测运行时与任务执行入口。

use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        Arc, Mutex, MutexGuard, Weak,
    },
    time::{Duration, Instant},
};

use arc_swap::ArcSwap;
use rusqlite::Transaction;
use tokio::{
    sync::{mpsc, Notify, OwnedSemaphorePermit, Semaphore},
    task::{Id, JoinError, JoinSet},
};

use crate::{
    config::model::{Config, PlaylistSource, ProxyCfg},
    http::routes::stream as stream_headers,
    m3u,
    quality::{
        admission::{
            candidate_rules, rule_hash, url_hash_hex, Candidate, CandidateScope, ProbeSignature,
        },
        cache::{
            self, Capabilities, FlightAwait, FlightOutcome, FlightTicket, ProbeCacheKey,
            ProbeKeyInputs,
        },
        gate::{self, CandidateOutcome, PreparedProbe, RunMemo},
        identity::{
            self, candidate_fingerprint, encode_length_prefixed, sha256_hex, FingerprintInput,
            PendingKind, PENDING_PAYLOAD_VERSION,
        },
        probe::{self, ProbeGates},
        queue::{
            CancelFlag, DispatchedTask, FinishOutcome, ParentKind, ParentState, QualityQueue,
            SampleClass, SampleOutcome, SampleSummary, SlotKey, Task, TaskDisposition, TaskKind,
            TaskReport, TaskStats, TaskTrigger,
        },
        rules::{evaluate, Measurement, Reason, Verdict},
        task_store::{
            GuardScope, LedgerRow, LedgerStatus, PendingPayload, PendingRow, PendingState,
            StoredMeasurement, TaskStore, LEASE_SECS,
        },
    },
    state::AppState,
    subscription,
};

/// 硬超时下限。软预算更大时以软预算为准。
const HARD_TIMEOUT_SECS: u64 = 600;

/// 配置变更的轮询间隔。用于后台调整 worker 数。
const WORKER_CONTROL_INTERVAL: Duration = Duration::from_millis(500);

/// 三个信号量的容量三元组。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SemaphoreCapacities {
    probes: usize,
    captures: usize,
    ffprobes: usize,
}

/// 三个信号量组成的一套运行时快照。
struct SemaphoreSet {
    probes: Arc<Semaphore>,
    captures: Arc<Semaphore>,
    ffprobes: Arc<Semaphore>,
    capacities: SemaphoreCapacities,
}

/// 按配置计算三个信号量的容量。
fn semaphore_capacities(config: &Config) -> SemaphoreCapacities {
    let concurrency = usize::try_from(config.quality.concurrency)
        .unwrap_or(1)
        .clamp(1, 32);
    let sample_bytes = (config.quality.ffprobe_sample_kb as usize).saturating_mul(1024);
    let capture_permits = probe::capture_permits(concurrency, sample_bytes);
    let ffprobe_permits = usize::try_from(config.quality.probe_concurrency)
        .unwrap_or(1)
        .clamp(1, 4);
    SemaphoreCapacities {
        probes: concurrency,
        captures: capture_permits,
        ffprobes: ffprobe_permits,
    }
}

/// 按配置生成三个信号量。
fn build_semaphores(config: &Config) -> SemaphoreSet {
    let capacities = semaphore_capacities(config);
    SemaphoreSet {
        probes: Arc::new(Semaphore::new(capacities.probes)),
        captures: Arc::new(Semaphore::new(capacities.captures)),
        ffprobes: Arc::new(Semaphore::new(capacities.ffprobes)),
        capacities,
    }
}

/// 进程级探测运行时。整套信号量可按新配置原子重建。
pub struct ProbeRuntime {
    semaphores: ArcSwap<SemaphoreSet>,
    reconfigure_lock: Mutex<()>,
}

impl ProbeRuntime {
    /// 按配置创建运行时。
    pub fn new(config: &Config) -> Self {
        Self {
            semaphores: ArcSwap::from_pointee(build_semaphores(config)),
            reconfigure_lock: Mutex::new(()),
        }
    }

    /// 容量变化时按新配置重建全部信号量；容量相同则为无操作。
    ///
    /// 在途许可仍属于旧信号量，释放后不归还新信号量。
    pub fn reconfigure(&self, config: &Config) {
        let _guard = self
            .reconfigure_lock
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let desired = semaphore_capacities(config);
        if self.semaphores.load().capacities == desired {
            return;
        }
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
    pub reserved_channels: Arc<AtomicUsize>,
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
            reserved_channels: Arc::new(AtomicUsize::new(0)),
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

    /// 原子预留最多 `want` 个频道处理名额。返回实际预留数。
    ///
    /// 上限为 0 表示不限，只计数不设上限。
    pub fn reserve_channels(&self, want: usize) -> usize {
        if want == 0 {
            return 0;
        }
        if self.max_channels == 0 {
            self.reserved_channels.fetch_add(want, Ordering::SeqCst);
            return want;
        }
        let mut current = self.reserved_channels.load(Ordering::SeqCst);
        loop {
            let remaining = self.max_channels.saturating_sub(current);
            if remaining == 0 {
                return 0;
            }
            let granted = want.min(remaining);
            match self.reserved_channels.compare_exchange_weak(
                current,
                current.saturating_add(granted),
                Ordering::SeqCst,
                Ordering::SeqCst,
            ) {
                Ok(_) => return granted,
                Err(actual) => current = actual,
            }
        }
    }

    /// 共享频道上限是否已耗尽。上限为 0 表示不限。
    pub fn channels_exhausted(&self) -> bool {
        self.max_channels > 0 && self.reserved_channels.load(Ordering::SeqCst) >= self.max_channels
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
    /// 缓存路径已准备并解析的探测参数。为空时由探测适配器自行准备。
    pub(crate) prepared: Option<PreparedProbe>,
}

/// worker 单次探测结果：真实探测、缓存复用或等待共享。
#[derive(Debug, Clone)]
pub(crate) struct WorkerProbeResult {
    pub outcome: CandidateOutcome,
    pub class: SampleClass,
    pub measured_at: i64,
    pub cached: bool,
    pub cacheable: bool,
    pub probe_group: String,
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
        match request.prepared.as_ref() {
            Some(prepared) => {
                gate::execute_direct_prepared_probe(
                    state,
                    request.config.as_ref(),
                    &request.candidate,
                    prepared,
                    &request.gates,
                )
                .await
            }
            None => {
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

/// 结束一个已派发但未能执行的任务，释放槽并触发父运行后续。
async fn finish_failed_dispatch(shared: &PoolShared, dispatched: DispatchedTask, note: &str) {
    let task = dispatched.task;
    let report = failure_report(&task, note);
    let outcome = shared.queue.finish(
        &task.task_id,
        task.generation,
        report,
        crate::schedule::now_epoch(),
    );
    shared.runner.after_finish(&outcome, &shared.queue).await;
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
    async fn dispatch(&mut self, shared: &Arc<PoolShared>) {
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
                    finish_failed_dispatch(shared, dispatched, "worker 通道已关闭").await;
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
    async fn handle_join(
        &mut self,
        shared: &Arc<PoolShared>,
        joined: Result<(Id, u64), JoinError>,
    ) {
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
                        let panics = shared.panics.fetch_add(1, Ordering::SeqCst) + 1;
                        tracing::warn!(
                            worker_id,
                            panics,
                            live = shared.live.load(Ordering::SeqCst),
                            "质量 worker 异常退出，重新派发 worker"
                        );
                    }
                    let current = lock_current(&shared.current).remove(&worker_id);
                    if let Some(dispatched) = current {
                        finish_failed_dispatch(shared, dispatched, "worker 异常退出").await;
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
            state.dispatch(&shared).await;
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
            DispatcherWake::Join(joined) => state.handle_join(&shared, joined).await,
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

    async fn after_finish(&self, outcome: &FinishOutcome, queue: &Arc<QualityQueue>) {
        if !outcome.applied {
            return;
        }
        let Some(state) = self.state.upgrade() else {
            return;
        };
        let now = crate::schedule::now_epoch();
        let Some(run_id) = outcome.parent_ready.as_deref() else {
            update_source_gate_after_finish(&state, &outcome.slot, outcome.disposition, queue, now);
            return;
        };
        let parent_before = queue.parent_snapshot(run_id, now);
        let parent_kind = parent_before.as_ref().map(|snapshot| snapshot.kind);
        let source_slots: Vec<String> = parent_before
            .as_ref()
            .map(|snapshot| {
                snapshot
                    .children
                    .iter()
                    .filter_map(|child| match &child.slot {
                        SlotKey::Source(source_id) if !source_id.is_empty() => {
                            Some(source_id.clone())
                        }
                        _ => None,
                    })
                    .collect()
            })
            .unwrap_or_default();
        let commit = crate::quality::commit::commit_parent_outcome(&state, run_id, now).await;
        let mut report = commit.report;
        if !commit.stale_sources.is_empty() {
            if queue.retry_stale_children(run_id, &commit.stale_sources, now) {
                for source_id in &commit.stale_sources {
                    state.sources.set_gate_phase(source_id, "queued", now);
                }
                tracing::info!(
                    run_id = %run_id,
                    sources = ?commit.stale_sources,
                    "检测期间源已更新，重新检查变化的源"
                );
            }
            return;
        }
        if let Some(before) = parent_before {
            report.stats.bytes = report.stats.bytes.saturating_add(before.stats.bytes);
        }
        let finished = match report.disposition {
            TaskDisposition::Done => {
                queue.finish_parent(run_id, ParentState::Done, report.stats.clone(), now)
            }
            TaskDisposition::Failed => {
                queue.finish_parent(run_id, ParentState::Failed, report.stats.clone(), now)
            }
            _ => false,
        };
        if finished {
            write_parent_meta(
                &state,
                run_id,
                parent_kind,
                &report.stats,
                report.note.as_deref(),
                now,
            );
        } else {
            return;
        }
        for source_id in source_slots {
            update_source_gate_after_finish(
                &state,
                &SlotKey::Source(source_id),
                report.disposition,
                queue,
                now,
            );
        }
    }
}

/// 父运行终态后的元数据写入。
fn write_parent_meta(
    state: &AppState,
    run_id: &str,
    kind: Option<ParentKind>,
    stats: &TaskStats,
    note: Option<&str>,
    now: i64,
) {
    let mut summary = serde_json::json!({
        "tested": stats.tested,
        "admitted": stats.admitted,
        "removed": stats.removed,
        "rejected": stats.rejected,
        "skipped": stats.skipped,
        "hidden": stats.hidden,
        "real_probes": stats.real_probes,
        "cache_reused": stats.cache_reused,
        "host_reused": stats.host_reused,
        "bytes": stats.bytes,
    });
    if let Some(note) = note {
        if let Some(object) = summary.as_object_mut() {
            object.insert("note".into(), serde_json::json!(note));
        }
    }
    match kind {
        Some(ParentKind::Periodic) => {
            let _ = state
                .quality_store
                .meta_set("last_run_at", &now.to_string());
            let config = state.snapshot();
            if let Some(next) = crate::quality::schedule::next_run_at(&config, now, now) {
                let _ = state
                    .quality_store
                    .meta_set("next_run_at", &next.to_string());
            }
            let _ = state.quality_store.meta_set("last_run_id", run_id);
            let _ = state
                .quality_store
                .meta_set("last_run_summary", &summary.to_string());
        }
        Some(ParentKind::Manual) => {
            let _ = state.quality_store.meta_set("last_run_id", run_id);
            let _ = state
                .quality_store
                .meta_set("last_run_summary", &summary.to_string());
        }
        Some(ParentKind::SyntheticRetryAll) | None => {}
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

/// 执行一个队列任务。
pub async fn execute_task(state: &Arc<AppState>, dispatched: DispatchedTask) -> TaskReport {
    let started = Instant::now();
    let task = dispatched.task;
    let now = crate::schedule::now_epoch();
    let queue_before = state.quality_queue.snapshot(now);
    tracing::debug!(
        task_id = %task.task_id,
        kind = ?task.kind,
        queue_len = queue_before.queued,
        running_slots = queue_before.running,
        "质量任务开始"
    );
    if let SlotKey::Source(source_id) = &task.slot {
        if !source_id.is_empty() {
            state.sources.set_gate_phase(source_id, "gating", now);
        }
    }
    let mut report = match task.kind {
        TaskKind::AdmissionSync | TaskKind::AdmissionRetry => {
            execute_admission(state, &task, now).await
        }
        TaskKind::Detect => execute_detect(state, &task, now).await,
    };
    report.stats.duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    tracing::debug!(
        task_id = %report.task_id,
        kind = ?task.kind,
        disposition = ?report.disposition,
        tested = report.stats.tested,
        real_probes = report.stats.real_probes,
        bytes = report.stats.bytes,
        duration_ms = report.stats.duration_ms,
        "质量任务结束"
    );
    report
}

/// 源任务结束后按待决与队列状态写门控终态。
fn update_source_gate_after_finish(
    state: &AppState,
    task_slot: &SlotKey,
    disposition: TaskDisposition,
    queue: &QualityQueue,
    now: i64,
) {
    let SlotKey::Source(source_id) = task_slot else {
        return;
    };
    if source_id.is_empty() || disposition == TaskDisposition::Yielded {
        return;
    }
    let slot_running = queue
        .snapshot(now)
        .slots
        .iter()
        .any(|slot| slot.slot == *task_slot && slot.running_task.is_some());
    if slot_running {
        return;
    }
    let fixed_phase = match disposition {
        TaskDisposition::Superseded => Some("cancelled"),
        TaskDisposition::Failed => Some("paused"),
        _ => {
            let pending = state
                .task_store
                .pending_for_source(source_id)
                .unwrap_or_default();
            if pending
                .iter()
                .any(|row| row.state == PendingState::Held || row.attempts > 0)
            {
                Some("paused")
            } else if !pending.is_empty() {
                Some("queued")
            } else {
                None
            }
        }
    };
    let _ = queue.with_idle_slot(task_slot, |has_queued| {
        let phase = match fixed_phase {
            Some(phase) => phase,
            None if has_queued => "queued",
            None => "done",
        };
        state.sources.set_gate_phase(source_id, phase, now);
    });
}

async fn execute_admission(state: &Arc<AppState>, task: &Task, now: i64) -> TaskReport {
    let source_id = match &task.slot {
        SlotKey::Source(id) => id.clone(),
        SlotKey::ManualChannel { .. } => return failure_report(task, "手动槽不执行准入任务"),
    };
    let config = state.snapshot();
    let Some(source) = config
        .playlist
        .sources
        .iter()
        .find(|source| source.id == source_id)
        .cloned()
    else {
        return failure_report(task, "订阅源不存在");
    };
    let rows = match state.task_store.pending_for_source(&source_id) {
        Ok(rows) => rows,
        Err(error) => return failure_report(task, &format!("读取 pending 失败: {error}")),
    };
    let retry = task.kind == TaskKind::AdmissionRetry;
    let rows: Vec<PendingRow> = rows
        .into_iter()
        .filter(|row| {
            row.source_id == source_id
                && row.incarnation == task.incarnation
                && row.generation == task.generation
                && (!retry || (row.next_due <= now && row.guard_scope == task.guard_scope))
        })
        .collect();
    if rows.is_empty() {
        return TaskReport {
            task_id: task.task_id.clone(),
            generation: task.generation,
            disposition: TaskDisposition::Done,
            stats: TaskStats::default(),
            samples: Vec::new(),
            note: None,
        };
    }
    let ffprobe_ready = if config.quality.ffprobe {
        state.ffprobe_ready().await
    } else {
        false
    };
    let work =
        match build_admission_work(&config, &source, &rows, task.body.as_deref(), ffprobe_ready) {
            Ok(work) => work,
            Err(error) => return failure_report(task, &format!("构造准入工作失败: {error}")),
        };
    let items = match work {
        AdmissionWork::Items(items) => items,
        AdmissionWork::NeedsResync => {
            if let Err(error) = mark_source_resync(state, &source_id, &config, &source, task, now) {
                tracing::warn!(source = %source_id, %error, "标记源重新同步失败");
            }
            return failure_report(task, "需要重新同步");
        }
    };
    if items.is_empty() {
        return TaskReport {
            task_id: task.task_id.clone(),
            generation: task.generation,
            disposition: TaskDisposition::Done,
            stats: TaskStats::default(),
            samples: Vec::new(),
            note: None,
        };
    }
    let budget = Arc::new(TaskGroupBudget::from_config(
        &config,
        task.cancel.clone(),
        task.yield_requested.clone(),
    ));
    let prober_slot = state.prober.load_full();
    let prober: Arc<dyn Prober> = (*prober_slot).clone();
    let outcome = probe_task(
        state,
        task,
        items,
        prober,
        state.probe_runtime.clone(),
        budget.clone(),
        now,
    )
    .await;
    tracing::debug!(
        task_id = %task.task_id,
        stop = ?outcome.stop,
        tested = outcome.samples.len(),
        remaining = outcome.remaining_pending_ids.len(),
        "准入任务探测阶段结束"
    );
    let mut report =
        crate::quality::commit::commit_single(state, task, &outcome.samples, outcome.stop, now)
            .await;
    report.stats.bytes = report.stats.bytes.saturating_add(outcome.bytes);
    if report.disposition != TaskDisposition::Failed {
        match outcome.stop {
            StopReason::Cancelled => report.disposition = TaskDisposition::Superseded,
            StopReason::Yielded => report.disposition = TaskDisposition::Yielded,
            _ => {}
        }
    }
    let should_retry = matches!(
        outcome.stop,
        StopReason::Yielded | StopReason::SoftBudget | StopReason::Truncated | StopReason::TimedOut
    ) && !outcome.remaining_pending_ids.is_empty();
    if should_retry {
        let (incarnation, generation) = state
            .task_store
            .source_state(&source_id)
            .ok()
            .flatten()
            .map(|row| (row.incarnation, row.generation))
            .unwrap_or_else(|| (task.incarnation.clone(), task.generation));
        let retry_task =
            Task::admission_retry(task.slot.clone(), &source_id, &incarnation, generation, now);
        state.quality_queue.enqueue(retry_task, now);
    }
    report
}

fn mark_source_resync(
    state: &Arc<AppState>,
    source_id: &str,
    config: &Config,
    source: &PlaylistSource,
    task: &Task,
    now: i64,
) -> anyhow::Result<()> {
    with_conn_tx(state, |tx| {
        let mut row = match TaskStore::source_state_tx(tx, source_id)? {
            Some(row) => row,
            None => crate::quality::task_store::SourceState {
                source_id: source_id.to_string(),
                incarnation: task.incarnation.clone(),
                generation: task.generation.max(1),
                plan_hash: identity::plan_hash(config, source),
                resync_due: 0,
                recovery_attempts: 0,
                recovery_next_due: 0,
                updated_at: now,
            },
        };
        row.resync_due = now;
        row.updated_at = now;
        TaskStore::put_source_state_tx(tx, &row)
    })
}

async fn execute_detect(state: &Arc<AppState>, task: &Task, now: i64) -> TaskReport {
    let config = state.snapshot();
    let run_id = task.parent_run_id.clone().or_else(|| task.run_id.clone());
    let snapshot = run_id
        .as_deref()
        .and_then(|id| state.quality_queue.parent_snapshot(id, now));
    let scope = snapshot
        .as_ref()
        .map(|snapshot| snapshot.scope.clone())
        .or_else(|| task.scope.clone())
        .unwrap_or(crate::quality::state::RunScope::All);
    let trigger = match snapshot.as_ref().map(|snapshot| snapshot.trigger) {
        Some(crate::quality::engine::RunTrigger::Manual) => TaskTrigger::Manual,
        Some(crate::quality::engine::RunTrigger::Schedule) => TaskTrigger::Periodic,
        None if task.include_not_due => TaskTrigger::Manual,
        None => TaskTrigger::Periodic,
    };
    let include_not_due = snapshot
        .as_ref()
        .map(|snapshot| snapshot.include_not_due)
        .unwrap_or(task.include_not_due);
    let measure_only = snapshot
        .as_ref()
        .map(|snapshot| snapshot.measure_only)
        .unwrap_or(false)
        || !config.quality.enabled;
    if config.quality.ffprobe {
        // 预热缓存，保证工作项、探测与提交使用同一就绪状态。
        let _ = state.ffprobe_ready().await;
    }
    let mut work = match crate::quality::schedule::build_detect_work(
        state,
        &config,
        &scope,
        trigger,
        include_not_due,
        measure_only,
        now,
    ) {
        Ok(work) => work,
        Err(error) => return failure_report(task, &format!("构造检测工作失败: {error}")),
    };
    let items = work
        .iter_mut()
        .find(|(slot, _)| slot == &task.slot)
        .map(|(_, items)| std::mem::take(items))
        .unwrap_or_default();
    if items.is_empty() {
        return TaskReport {
            task_id: task.task_id.clone(),
            generation: task.generation,
            disposition: TaskDisposition::Done,
            stats: TaskStats::default(),
            samples: Vec::new(),
            note: None,
        };
    }
    let mut probe_ctx_task = task.clone();
    if let SlotKey::Source(source_id) = &task.slot {
        if let Ok(Some(source_state)) = state.task_store.source_state(source_id) {
            if probe_ctx_task.incarnation.is_empty() {
                probe_ctx_task.incarnation = source_state.incarnation;
            }
            if probe_ctx_task.generation == 0 {
                probe_ctx_task.generation = source_state.generation;
            }
        }
    }
    let budget = run_id
        .as_deref()
        .and_then(|id| state.quality_queue.parent_budget(id, &config))
        .unwrap_or_else(|| {
            Arc::new(TaskGroupBudget::from_config(
                &config,
                task.cancel.clone(),
                task.yield_requested.clone(),
            ))
        });
    let prober_slot = state.prober.load_full();
    let prober: Arc<dyn Prober> = (*prober_slot).clone();
    let outcome = probe_task(
        state,
        &probe_ctx_task,
        items,
        prober,
        state.probe_runtime.clone(),
        budget.clone(),
        now,
    )
    .await;
    tracing::debug!(
        task_id = %task.task_id,
        stop = ?outcome.stop,
        tested = outcome.samples.len(),
        remaining = outcome.remaining_pending_ids.len(),
        "检测任务探测阶段结束"
    );
    let mut stats = TaskStats::default();
    crate::quality::commit::fill_probe_counts(&mut stats, &outcome.samples);
    stats.tested = outcome.samples.len();
    stats.bytes = outcome.bytes;
    let disposition = match outcome.stop {
        StopReason::Cancelled => TaskDisposition::Superseded,
        StopReason::Yielded => TaskDisposition::Yielded,
        _ => TaskDisposition::Done,
    };
    let samples = if disposition == TaskDisposition::Superseded {
        Vec::new()
    } else {
        outcome.samples
    };
    TaskReport {
        task_id: task.task_id.clone(),
        generation: task.generation,
        disposition,
        stats,
        samples,
        note: None,
    }
}

/// 工作项类别。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkItemClass {
    Materialized,
    PendingNew,
    PendingUrlChange,
    ManualChannel,
    /// 已移除的结果记录，按记录地址重测并恢复准入。
    OrphanResult,
}

/// 单个探测工作项。
#[derive(Debug, Clone)]
pub struct WorkItem {
    pub candidate: Candidate,
    pub pending_id: Option<i64>,
    pub payload: Option<PendingPayload>,
    pub identity_key: String,
    pub candidate_fingerprint: Option<String>,
    pub class: WorkItemClass,
}

/// 准入工作项构造结果。
#[derive(Debug, Clone)]
pub enum AdmissionWork {
    Items(Vec<WorkItem>),
    NeedsResync,
}

/// 探测停止原因。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopReason {
    Done,
    Cancelled,
    Yielded,
    SoftBudget,
    Truncated,
    TimedOut,
}

/// 探测阶段结果。提交由后续阶段处理。
#[derive(Debug, Clone)]
pub struct ProbeOutcome {
    pub samples: Vec<SampleSummary>,
    pub remaining_pending_ids: Vec<i64>,
    pub stop: StopReason,
    pub bytes: u64,
}

/// 指纹用规范 URL：去首尾空白，保留 `$` 后缀原样。
pub(crate) fn canonical_url(url: &str) -> &str {
    url.trim()
}

/// 探测请求头摘要。名称与值按顺序编码。
pub(crate) fn headers_digest(headers: &[(String, String)]) -> String {
    let mut fields: Vec<&[u8]> = Vec::with_capacity(1 + headers.len() * 2);
    fields.push(b"headers");
    for (name, value) in headers {
        fields.push(name.as_bytes());
        fields.push(value.as_bytes());
    }
    sha256_hex(&encode_length_prefixed(&fields))
}

/// 有效代理摘要。未配置代理返回空串。
pub(crate) fn proxy_digest(proxy: Option<&ProxyCfg>) -> String {
    let Some(proxy) = proxy else {
        return String::new();
    };
    let mut fields: Vec<&[u8]> = vec![b"proxy", proxy.kind.as_bytes(), proxy.addr.as_bytes()];
    match &proxy.user {
        Some(user) => {
            fields.push(b"user");
            fields.push(user.as_bytes());
        }
        None => fields.push(b"no-user"),
    }
    match &proxy.pass {
        Some(pass) => {
            fields.push(b"pass");
            fields.push(pass.as_bytes());
        }
        None => fields.push(b"no-pass"),
    }
    sha256_hex(&encode_length_prefixed(&fields))
}

/// 探测设施签名的稳定指纹。
pub(crate) fn probe_fingerprint(probe: &ProbeSignature) -> String {
    let values = [
        probe.probe_mode.clone(),
        probe.ffprobe.to_string(),
        probe.ffprobe_ready.to_string(),
        probe.ffprobe_sample_kb.to_string(),
        probe.ffprobe_min_speed_mib_bits.to_string(),
        probe.sample_segments.to_string(),
        probe.sample_bytes_kb.to_string(),
        probe.sample_secs_bits.to_string(),
        probe.timeout_secs.to_string(),
        probe.speed_timeout_secs.to_string(),
        probe.max_playlist_kb.to_string(),
        probe.ffprobe_timeout_secs.to_string(),
        probe.max_ffprobe_per_run.to_string(),
    ];
    let encoded_fields: Vec<&[u8]> = values.iter().map(String::as_bytes).collect();
    let mut payload = b"tvb-probe-fingerprint-v1".to_vec();
    payload.extend_from_slice(&encode_length_prefixed(&encoded_fields));
    sha256_hex(&payload)
}

/// 按当前配置与探测就绪状态计算候选指纹。
pub(crate) fn candidate_fingerprint_for(
    source_id: &str,
    incarnation: &str,
    identity_key: &str,
    candidate: &Candidate,
    config: &Config,
    ffprobe_ready: bool,
) -> String {
    let probe = ProbeSignature::from_config(config, ffprobe_ready);
    let rule = rule_hash(&candidate.rules, &probe);
    let probe_value = probe_fingerprint(&probe);
    let headers = headers_digest(&candidate.headers);
    let proxy = proxy_digest(candidate.proxy.as_ref());
    candidate_fingerprint(&FingerprintInput {
        source_id,
        incarnation,
        identity_key,
        canonical_url: canonical_url(&candidate.url),
        headers_digest: &headers,
        proxy_digest: &proxy,
        rule_hash: &rule,
        probe_fingerprint: &probe_value,
    })
}

fn header_pairs(headers: &[serde_json::Value]) -> Vec<(String, String)> {
    headers
        .iter()
        .filter_map(|entry| {
            let table = entry.as_object()?;
            let name = table.get("name")?.as_str()?.trim();
            let value = table.get("value")?.as_str()?.trim();
            (!name.is_empty()).then(|| (name.to_string(), value.to_string()))
        })
        .collect()
}

fn group_matches_without_quality(
    planned: &subscription::PlannedGroup,
    stored: &subscription::PlannedGroup,
) -> bool {
    planned.original == stored.original
        && planned.target == stored.target
        && planned.name == stored.name
        && planned.merge_id == stored.merge_id
        && planned.count == stored.count
}

/// 由 pending 载荷构造当前配置下的候选。缺少 URL 变化旧频道时返回 `None`。
pub(crate) fn pending_candidate(
    config: &Config,
    source: &PlaylistSource,
    row: &PendingRow,
    payload: &PendingPayload,
) -> anyhow::Result<Option<Candidate>> {
    let planned = &payload.channel;
    let planned_group = &payload.group;
    let existing = if row.kind == PendingKind::UrlChange {
        match identity::locate_existing_channel(config, source, row) {
            Some(found) => Some(found),
            None => return Ok(None),
        }
    } else {
        None
    };
    let target = identity::pending_target_group(config, source, planned_group);
    let mut rules = candidate_rules(config, source, existing, target);
    if row.kind == PendingKind::UrlChange {
        if let Some((group, channel)) = existing {
            let mut next = channel.clone();
            next.url = planned.url.clone();
            rules = candidate_rules(config, source, Some((group, &next)), target);
        }
    }
    if existing.is_none() {
        rules.enabled = config.quality.enabled
            && crate::quality::exempt::candidate(
                source,
                target,
                &planned.source_group,
                &planned.rule_key,
                &planned.url,
            )
            .is_none();
    }
    let proxy = existing
        .and_then(|(group, channel)| config.proxy_for(&group.id, &channel.id))
        .or_else(|| target.and_then(|group| group.proxy.as_ref()))
        .or(source.proxy.as_ref())
        .cloned();
    let header_group = existing.map(|(group, _)| group).or(target);
    let channel_agent =
        existing.and_then(|(_, channel)| stream_headers::user_agent(&channel.extra));
    let headers = match header_group {
        Some(group) => stream_headers::merge_upstream_headers(
            &group.headers,
            stream_headers::user_agent(&group.extra),
            &planned.headers,
            channel_agent,
        ),
        None => header_pairs(&planned.headers),
    };
    Ok(Some(Candidate {
        key: row.planned_key.clone(),
        scope: CandidateScope::Sync,
        source_id: source.id.clone(),
        source_key: row.planned_key.clone(),
        gid: row.existing_gid.clone(),
        cid: row.existing_cid.clone(),
        name: planned.name.clone(),
        target_group: planned_group.name.clone(),
        source_name: planned.source_name.clone(),
        source_group: planned.source_group.clone(),
        tvg_id: planned.tvg_id.clone().unwrap_or_default(),
        url: planned.url.clone(),
        existing_url: if row.kind == PendingKind::UrlChange {
            existing.map(|(_, channel)| channel.url.clone())
        } else {
            None
        },
        headers,
        proxy,
        rules,
        url_hash: url_hash_hex(&planned.url),
        is_url_change: row.kind == PendingKind::UrlChange,
        sync_follow: existing.is_none_or(|(_, channel)| channel.sync_follow),
        offline_on_fail: existing
            .is_some_and(|(group, channel)| config.offline_on_fail_for(&group.id, &channel.id)),
        interval_secs: config.quality.interval_hours.saturating_mul(3_600),
        previous_first_fail_at: None,
    }))
}

pub(crate) fn work_item_from_payload(
    config: &Config,
    source: &PlaylistSource,
    row: &PendingRow,
    payload: PendingPayload,
    ffprobe_ready: bool,
) -> anyhow::Result<Option<WorkItem>> {
    let Some(candidate) = pending_candidate(config, source, row, &payload)? else {
        return Ok(None);
    };
    let identity_key =
        identity::identity_key(row.kind, &row.planned_key, &row.existing_key).to_string();
    let fingerprint = candidate_fingerprint_for(
        &row.source_id,
        &row.incarnation,
        &identity_key,
        &candidate,
        config,
        ffprobe_ready,
    );
    Ok(Some(WorkItem {
        candidate,
        pending_id: Some(row.id),
        payload: Some(payload),
        identity_key,
        candidate_fingerprint: Some(fingerprint),
        class: match row.kind {
            PendingKind::New => WorkItemClass::PendingNew,
            PendingKind::UrlChange => WorkItemClass::PendingUrlChange,
        },
    }))
}

/// 由 pending 行构造准入工作项。正文存在时重新规划并核对身份。
pub fn build_admission_work(
    config: &Config,
    source: &PlaylistSource,
    rows: &[PendingRow],
    body: Option<&str>,
    ffprobe_ready: bool,
) -> anyhow::Result<AdmissionWork> {
    for row in rows {
        if row.payload_version != PENDING_PAYLOAD_VERSION {
            return Ok(AdmissionWork::NeedsResync);
        }
    }
    if rows.is_empty() {
        return Ok(AdmissionWork::Items(Vec::new()));
    }
    let mut items = Vec::with_capacity(rows.len());
    match body {
        Some(text) => {
            let entries = m3u::parse_auto(text);
            let plan = subscription::plan(config, source, &entries);
            let current_plan_hash = identity::plan_hash(config, source);
            if rows.iter().any(|row| row.plan_hash != current_plan_hash) {
                return Ok(AdmissionWork::NeedsResync);
            }
            let paired = subscription::pair_source_channels(config, &source.id, &plan);
            let replacements = subscription::match_replacements(config, source, &plan, &paired);
            let targets = gate::select_targets(config, source, &plan, None, 0);
            let new_keys: HashSet<&str> = targets.new_all.iter().map(String::as_str).collect();
            for row in rows {
                let stored_payload: PendingPayload = match serde_json::from_str(&row.payload) {
                    Ok(payload) => payload,
                    Err(_) => return Ok(AdmissionWork::NeedsResync),
                };
                let Some(index) = plan
                    .channels
                    .iter()
                    .position(|channel| channel.key == row.planned_key)
                else {
                    return Ok(AdmissionWork::NeedsResync);
                };
                let planned = &plan.channels[index];
                let Some(group) = plan
                    .groups
                    .iter()
                    .find(|group| group.target == planned.target)
                else {
                    return Ok(AdmissionWork::NeedsResync);
                };
                let paired_existing = paired.get(index).and_then(|entry| *entry);
                match row.kind {
                    PendingKind::New => {
                        if paired_existing.is_some()
                            || replacements.url_changes.contains_key(&row.planned_key)
                            || !new_keys.contains(row.planned_key.as_str())
                        {
                            return Ok(AdmissionWork::NeedsResync);
                        }
                    }
                    PendingKind::UrlChange => {
                        let actual = if let Some((group, channel)) = paired_existing {
                            if url_hash_hex(&channel.url) == url_hash_hex(&planned.url) {
                                return Ok(AdmissionWork::NeedsResync);
                            }
                            Some((
                                group.id.clone(),
                                channel.id.clone(),
                                channel.source_key.clone(),
                            ))
                        } else {
                            replacements
                                .url_changes
                                .get(&row.planned_key)
                                .map(|reference| {
                                    (
                                        reference.gid.clone(),
                                        reference.cid.clone(),
                                        reference.source_key.clone(),
                                    )
                                })
                        };
                        let Some((gid, cid, source_key)) = actual else {
                            return Ok(AdmissionWork::NeedsResync);
                        };
                        if gid != row.existing_gid
                            || cid != row.existing_cid
                            || source_key != row.existing_key
                        {
                            return Ok(AdmissionWork::NeedsResync);
                        }
                    }
                }
                if planned != &stored_payload.channel
                    || !group_matches_without_quality(group, &stored_payload.group)
                {
                    return Ok(AdmissionWork::NeedsResync);
                }
                let payload = PendingPayload {
                    channel: planned.clone(),
                    group: group.clone(),
                };
                match work_item_from_payload(config, source, row, payload, ffprobe_ready)? {
                    Some(item) => items.push(item),
                    None => return Ok(AdmissionWork::NeedsResync),
                }
            }
        }
        None => {
            for row in rows {
                let payload: PendingPayload = match serde_json::from_str(&row.payload) {
                    Ok(payload) => payload,
                    Err(_) => return Ok(AdmissionWork::NeedsResync),
                };
                match work_item_from_payload(config, source, row, payload, ffprobe_ready)? {
                    Some(item) => items.push(item),
                    None => return Ok(AdmissionWork::NeedsResync),
                }
            }
        }
    }
    Ok(AdmissionWork::Items(items))
}

#[derive(Clone)]
struct ProbeContext {
    slot: SlotKey,
    task_id: String,
    incarnation: String,
    generation: u64,
    guard_scope: GuardScope,
    bypass_cache: bool,
    cancel: CancelFlag,
    yield_requested: CancelFlag,
    probed_bytes: Arc<AtomicU64>,
}

impl ProbeContext {
    fn from_task(task: &Task) -> Self {
        Self {
            slot: task.slot.clone(),
            task_id: task.task_id.clone(),
            incarnation: task.incarnation.clone(),
            generation: task.generation,
            guard_scope: task.guard_scope,
            bypass_cache: task.bypass_cache,
            cancel: task.cancel.clone(),
            yield_requested: task.yield_requested.clone(),
            probed_bytes: Arc::new(AtomicU64::new(0)),
        }
    }

    /// 记录本任务实际探测字节。
    fn record_probed_bytes(&self, bytes: u64) {
        self.probed_bytes.fetch_add(bytes, Ordering::SeqCst);
    }

    /// 本任务累计实际探测字节。
    fn probed_bytes(&self) -> u64 {
        self.probed_bytes.load(Ordering::SeqCst)
    }
}

fn with_conn_tx<T>(
    state: &AppState,
    run: impl FnOnce(&Transaction<'_>) -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    let mut conn = state.conn.lock().unwrap_or_else(|error| error.into_inner());
    let tx = conn.transaction()?;
    let value = run(&tx)?;
    tx.commit()?;
    Ok(value)
}

fn attempts_for(item: &WorkItem, attempts: &HashMap<i64, u32>) -> u32 {
    item.pending_id
        .and_then(|id| attempts.get(&id).copied())
        .unwrap_or(0)
}

fn resolve_upstream_for(item: &WorkItem) -> bool {
    matches!(
        item.class,
        WorkItemClass::Materialized | WorkItemClass::ManualChannel | WorkItemClass::OrphanResult
    )
}

fn stored_measurement(outcome: &CandidateOutcome, budget_cut: bool) -> StoredMeasurement {
    let measurement = &outcome.measurement;
    StoredMeasurement {
        reachable: measurement.reachable,
        probe_error: measurement.probe_error,
        error: measurement
            .error
            .as_deref()
            .map(identity::sanitize_error_text),
        http_status: measurement.http_status,
        delay_ms: measurement.delay_ms.map(u64::from),
        speed_mib: measurement.speed_mib,
        width: measurement.width.map(u32::from),
        height: measurement.height.map(u32::from),
        bytes: outcome.bytes,
        complete: !measurement.probe_error && !outcome.ffprobe_skipped && !budget_cut,
    }
}

pub(crate) fn measurement_from_stored(stored: &StoredMeasurement) -> Measurement {
    Measurement {
        reachable: stored.reachable,
        probe_error: stored.probe_error,
        http_status: stored.http_status,
        delay_ms: stored
            .delay_ms
            .map(|value| u32::try_from(value).unwrap_or(u32::MAX)),
        speed_mib: stored.speed_mib,
        width: stored
            .width
            .map(|value| u16::try_from(value).unwrap_or(u16::MAX)),
        height: stored
            .height
            .map(|value| u16::try_from(value).unwrap_or(u16::MAX)),
        error: stored.error.clone(),
    }
}

fn sample_outcome(probe_error: bool, verdict: &Verdict) -> SampleOutcome {
    if probe_error || verdict.reason == Reason::ProbeError {
        SampleOutcome::ProbeError
    } else if verdict.ok {
        SampleOutcome::Pass
    } else {
        SampleOutcome::Fail
    }
}

fn ledger_reuse_sample(
    state: &AppState,
    ctx: &ProbeContext,
    item: &WorkItem,
    attempts: u32,
    now: i64,
) -> Option<SampleSummary> {
    if ctx.bypass_cache
        || matches!(
            item.class,
            WorkItemClass::ManualChannel | WorkItemClass::OrphanResult
        )
    {
        return None;
    }
    let fingerprint = item.candidate_fingerprint.as_deref()?;
    if item.candidate.source_id.is_empty() || ctx.incarnation.is_empty() {
        return None;
    }
    let row =
        match state
            .task_store
            .ledger_get(&item.candidate.source_id, &ctx.incarnation, fingerprint)
        {
            Ok(row) => row?,
            Err(error) => {
                tracing::warn!(task_id = %ctx.task_id, %error, "读取探测账本失败");
                return None;
            }
        };
    let interval_secs = i64::try_from(item.candidate.interval_secs).unwrap_or(i64::MAX);
    if row.checked_at.saturating_add(interval_secs) <= now {
        return None;
    }
    let (class, outcome, measurement) = match row.status {
        LedgerStatus::Admitted | LedgerStatus::Kept => {
            let stored = serde_json::from_str::<StoredMeasurement>(&row.measurement).ok()?;
            if !stored.complete || stored.probe_error {
                return None;
            }
            (SampleClass::LedgerVerdictReuse, SampleOutcome::Pass, None)
        }
        LedgerStatus::Measured => {
            let stored = serde_json::from_str::<StoredMeasurement>(&row.measurement).ok()?;
            if !stored.complete || stored.probe_error {
                return None;
            }
            let measurement = measurement_from_stored(&stored);
            let verdict = evaluate(&item.candidate.rules, &measurement);
            let outcome = sample_outcome(measurement.probe_error, &verdict);
            (SampleClass::LedgerMeasurementReuse, outcome, Some(stored))
        }
        _ => return None,
    };
    Some(SampleSummary {
        slot: ctx.slot.clone(),
        source_id: item.candidate.source_id.clone(),
        incarnation: ctx.incarnation.clone(),
        generation: ctx.generation,
        pending_id: item.pending_id,
        candidate_fingerprint: Some(fingerprint.to_string()),
        gid: item.candidate.gid.clone(),
        cid: item.candidate.cid.clone(),
        source_key: item.candidate.source_key.clone(),
        url_hash: item.candidate.url_hash.clone(),
        upstream_fingerprint: String::new(),
        identity_key: item.identity_key.clone(),
        guard_scope: ctx.guard_scope,
        outcome,
        class,
        measured_at: row.checked_at,
        attempts,
        probe_group: fingerprint.to_string(),
        measurement,
        invalid: false,
        note: None,
    })
}

fn evaluate_stop_reason(
    ctx: &ProbeContext,
    budget: &TaskGroupBudget,
    processed: usize,
    total: usize,
) -> StopReason {
    if ctx.cancel.is_cancelled() || budget.cancel.is_cancelled() {
        return StopReason::Cancelled;
    }
    if ctx.yield_requested.is_cancelled() || budget.yield_requested.is_cancelled() {
        return StopReason::Yielded;
    }
    if processed >= total {
        return StopReason::Done;
    }
    if budget.time_exceeded() {
        return StopReason::TimedOut;
    }
    if budget.soft_exceeded() {
        return StopReason::SoftBudget;
    }
    if budget.byte_budget_exceeded() || budget.channels_exhausted() {
        return StopReason::Truncated;
    }
    StopReason::Done
}

enum BatchItemResult {
    Reused(Box<SampleSummary>),
    Probed {
        result: Box<WorkerProbeResult>,
        stored: StoredMeasurement,
        write_ledger: bool,
    },
    CancelledWaiter,
}

fn probe_flight_key(
    candidate: &Candidate,
    prepared: &PreparedProbe,
) -> (ProbeCacheKey, Capabilities) {
    let proxy_identity = gate::proxy_identity(prepared.proxy.as_ref());
    let key = cache::probe_cache_key(&ProbeKeyInputs {
        actual_url: probe::clean_url(&prepared.probe_url),
        resolver_fingerprint: &prepared.resolver_fingerprint,
        mode: prepared.mode,
        ffprobe_executed: prepared.ffprobe_executed,
        ffprobe_ready: prepared.limits.ffprobe_ready,
        max_resolution_px: candidate.rules.max_resolution_px,
        limits: &prepared.limits,
        headers: &prepared.headers,
        proxy_identity: &proxy_identity,
    });
    let required = Capabilities::required(prepared.mode, prepared.ffprobe_executed);
    (key, required)
}

fn candidate_verdict(config: &Config, candidate: &Candidate, measurement: &Measurement) -> Verdict {
    if gate::dash_url_change(candidate, config) {
        gate::reachability_only_verdict(measurement)
    } else {
        evaluate(&candidate.rules, measurement)
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_probe_outcome(
    state: &Arc<AppState>,
    config: &Arc<Config>,
    item: &WorkItem,
    prepared: Option<&PreparedProbe>,
    prober: &Arc<dyn Prober>,
    runtime: &Arc<ProbeRuntime>,
    budget: &Arc<TaskGroupBudget>,
    memo: &Arc<Mutex<RunMemo>>,
    ctx: &ProbeContext,
) -> CandidateOutcome {
    let permit = runtime.acquire_probe().await;
    let gates = ProbeGates {
        capture_semaphore: runtime.captures_arc(),
        ffprobe_semaphore: runtime.ffprobes_arc(),
        ffprobe_counter: budget.ffprobe_count.clone(),
        max_ffprobe_per_run: budget.max_ffprobe,
    };
    let request = ProbeRequest {
        candidate: item.candidate.clone(),
        config: config.clone(),
        resolve_upstream: resolve_upstream_for(item),
        gates,
        cancel: ctx.cancel.clone(),
        yield_requested: ctx.yield_requested.clone(),
        memo: memo.clone(),
        prepared: prepared.cloned(),
    };
    let outcome = prober.probe(state, request).await;
    drop(permit);
    budget.add_bytes(outcome.bytes);
    ctx.record_probed_bytes(outcome.bytes);
    outcome
}

#[allow(clippy::too_many_arguments)]
async fn run_real_probe(
    state: &Arc<AppState>,
    config: &Arc<Config>,
    item: &WorkItem,
    prepared: Option<&PreparedProbe>,
    prober: &Arc<dyn Prober>,
    runtime: &Arc<ProbeRuntime>,
    budget: &Arc<TaskGroupBudget>,
    memo: &Arc<Mutex<RunMemo>>,
    ctx: &ProbeContext,
    class: SampleClass,
    probe_group: String,
) -> (WorkerProbeResult, StoredMeasurement) {
    let mut outcome = run_probe_outcome(
        state, config, item, prepared, prober, runtime, budget, memo, ctx,
    )
    .await;
    if prepared.is_some_and(|prepared| prepared.ffprobe_skipped) {
        outcome.ffprobe_skipped = true;
    }
    let budget_cut =
        budget.byte_budget_exceeded() || budget.time_exceeded() || budget.soft_exceeded();
    let stored = stored_measurement(&outcome, budget_cut);
    let measured_at = crate::schedule::now_epoch();
    let result = WorkerProbeResult {
        outcome,
        class,
        measured_at,
        cached: false,
        cacheable: stored.complete,
        probe_group,
    };
    (result, stored)
}

/// 取任务级 Host 合并条目。Host 合并前需先跳过 URL 缓存/single-flight 结果。
fn host_reuse_entry(
    memo: &Arc<Mutex<RunMemo>>,
    candidate: &Candidate,
    config: &Config,
    prepared: &PreparedProbe,
) -> Option<(String, Measurement, i64)> {
    if prepared.resolve_error.is_some() {
        return None;
    }
    let dash_fallback = gate::dash_url_change(candidate, config);
    let memo = memo.lock().unwrap_or_else(|error| error.into_inner());
    gate::host_reuse_entry(
        &memo,
        candidate,
        prepared,
        config.quality.ffprobe,
        dash_fallback,
    )
}

/// 直接探测结果按 Host 规则写入任务级 Host 表；不完整结果不写入，不写入 Host 合并值。
fn record_host_entry(
    memo: &Arc<Mutex<RunMemo>>,
    candidate: &Candidate,
    config: &Config,
    prepared: &PreparedProbe,
    measurement: &Measurement,
    measured_at: i64,
    complete: bool,
) {
    if !complete || prepared.resolve_error.is_some() {
        return;
    }
    let dash_fallback = gate::dash_url_change(candidate, config);
    if !gate::should_use_host_cache(
        candidate,
        prepared.mode,
        config.quality.ffprobe,
        dash_fallback,
    ) {
        return;
    }
    let Some(host_key) = prepared.host_key.as_ref() else {
        return;
    };
    memo.lock()
        .unwrap_or_else(|error| error.into_inner())
        .insert_host(host_key.clone(), measurement.clone(), measured_at);
}

/// 在该 Host 档位轻探测后合并 Host 速率/延迟；合并判定失败返回 `None` 走真实探测。
#[allow(clippy::too_many_arguments)]
async fn host_reuse_probe(
    state: &Arc<AppState>,
    config: &Arc<Config>,
    item: &WorkItem,
    prepared: &PreparedProbe,
    prober: &Arc<dyn Prober>,
    runtime: &Arc<ProbeRuntime>,
    budget: &Arc<TaskGroupBudget>,
    memo: &Arc<Mutex<RunMemo>>,
    ctx: &ProbeContext,
    host_key: String,
    host_measurement: Measurement,
    host_measured_at: i64,
) -> Option<(WorkerProbeResult, StoredMeasurement)> {
    let host_prepared = PreparedProbe {
        mode: gate::host_cache_probe_mode(&item.candidate.rules),
        ffprobe_executed: false,
        ffprobe_skipped: false,
        ..prepared.clone()
    };
    let light = run_probe_outcome(
        state,
        config,
        item,
        Some(&host_prepared),
        prober,
        runtime,
        budget,
        memo,
        ctx,
    )
    .await;
    if ctx.cancel.is_cancelled() || budget.cancel.is_cancelled() {
        return None;
    }
    let bytes = light.bytes;
    let duration_ms = light.duration_ms;
    let merged = gate::reuse_host_measurement(light.measurement, &host_measurement);
    let verdict = candidate_verdict(config, &item.candidate, &merged);
    if !verdict.ok {
        return None;
    }
    let outcome = CandidateOutcome {
        candidate: item.candidate.clone(),
        measurement: merged,
        verdict,
        bytes,
        duration_ms,
        ffprobe_skipped: false,
    };
    let budget_cut =
        budget.byte_budget_exceeded() || budget.time_exceeded() || budget.soft_exceeded();
    let stored = stored_measurement(&outcome, budget_cut);
    let result = WorkerProbeResult {
        outcome,
        class: SampleClass::HostReuse,
        measured_at: host_measured_at,
        cached: true,
        cacheable: false,
        probe_group: host_key,
    };
    Some((result, stored))
}

fn cached_reuse_result(
    config: &Config,
    item: &WorkItem,
    cached: &cache::CachedProbe,
    probe_group: &str,
) -> Option<(WorkerProbeResult, StoredMeasurement)> {
    let stored = cached.measurement.clone();
    let measurement = measurement_from_stored(&stored);
    let verdict = candidate_verdict(config, &item.candidate, &measurement);
    let pass = verdict.ok && cached.complete && stored.complete && !stored.probe_error;
    if !pass {
        return None;
    }
    let outcome = CandidateOutcome {
        candidate: item.candidate.clone(),
        measurement,
        verdict,
        bytes: 0,
        duration_ms: 0,
        ffprobe_skipped: !cached.complete && !stored.probe_error,
    };
    Some((
        WorkerProbeResult {
            outcome,
            class: SampleClass::CacheReuse,
            measured_at: cached.measured_at,
            cached: true,
            cacheable: false,
            probe_group: probe_group.to_string(),
        },
        stored,
    ))
}

fn shared_waiter_result(
    config: &Config,
    item: &WorkItem,
    shared: FlightOutcome,
) -> (WorkerProbeResult, StoredMeasurement) {
    let stored = shared.measurement;
    let measurement = measurement_from_stored(&stored);
    let verdict = candidate_verdict(config, &item.candidate, &measurement);
    let ffprobe_skipped = !shared.complete && !stored.probe_error;
    let outcome = CandidateOutcome {
        candidate: item.candidate.clone(),
        measurement,
        verdict,
        bytes: 0,
        duration_ms: 0,
        ffprobe_skipped,
    };
    let result = WorkerProbeResult {
        outcome,
        class: SampleClass::RealProbe,
        measured_at: shared.measured_at,
        cached: false,
        cacheable: shared.complete,
        probe_group: shared.probe_group,
    };
    (result, stored)
}

#[allow(clippy::too_many_arguments)]
async fn probe_batch_item(
    state: Arc<AppState>,
    config: Arc<Config>,
    item: WorkItem,
    prober: Arc<dyn Prober>,
    runtime: Arc<ProbeRuntime>,
    budget: Arc<TaskGroupBudget>,
    memo: Arc<Mutex<RunMemo>>,
    ctx: ProbeContext,
    attempts: u32,
    now: i64,
    batch_index: usize,
    index: usize,
) -> BatchItemResult {
    if let Some(sample) = ledger_reuse_sample(&state, &ctx, &item, attempts, now) {
        return BatchItemResult::Reused(Box::new(sample));
    }
    let resolve_upstream = resolve_upstream_for(&item);
    let class = match item.class {
        WorkItemClass::ManualChannel => SampleClass::ManualChannel,
        WorkItemClass::OrphanResult => SampleClass::OrphanResult,
        _ => SampleClass::RealProbe,
    };
    let prepared =
        gate::prepare_probe(&state, config.as_ref(), &item.candidate, resolve_upstream).await;
    if !config.quality.probe_cache_enabled {
        if let Some((host_key, host_measurement, host_measured_at)) =
            host_reuse_entry(&memo, &item.candidate, config.as_ref(), &prepared)
        {
            if let Some((result, stored)) = host_reuse_probe(
                &state,
                &config,
                &item,
                &prepared,
                &prober,
                &runtime,
                &budget,
                &memo,
                &ctx,
                host_key,
                host_measurement,
                host_measured_at,
            )
            .await
            {
                return BatchItemResult::Probed {
                    result: Box::new(result),
                    stored,
                    write_ledger: false,
                };
            }
            if ctx.cancel.is_cancelled() || budget.cancel.is_cancelled() {
                return BatchItemResult::CancelledWaiter;
            }
        }
        let probe_group = format!("{}:{}:{}", ctx.task_id, batch_index, index);
        let (result, stored) = run_real_probe(
            &state,
            &config,
            &item,
            Some(&prepared),
            &prober,
            &runtime,
            &budget,
            &memo,
            &ctx,
            class,
            probe_group,
        )
        .await;
        record_host_entry(
            &memo,
            &item.candidate,
            config.as_ref(),
            &prepared,
            &result.outcome.measurement,
            result.measured_at,
            stored.complete,
        );
        return BatchItemResult::Probed {
            result: Box::new(result),
            stored,
            write_ledger: true,
        };
    }

    let (key, required) = probe_flight_key(&item.candidate, &prepared);
    let bypass = ctx.bypass_cache;
    if bypass {
        let leader =
            match state
                .probe_cache
                .join_flight(key.clone(), required, true, Instant::now())
            {
                FlightTicket::Leader(leader) => leader,
                _ => unreachable!("bypass 合并必须返回未注册 Leader"),
            };
        // bypass 只跳过 ProbeCache/账本复用与 single-flight 等待；Host 合并仍按规则应用。
        if let Some((host_key, host_measurement, host_measured_at)) =
            host_reuse_entry(&memo, &item.candidate, config.as_ref(), &prepared)
        {
            if let Some((result, stored)) = host_reuse_probe(
                &state,
                &config,
                &item,
                &prepared,
                &prober,
                &runtime,
                &budget,
                &memo,
                &ctx,
                host_key,
                host_measurement,
                host_measured_at,
            )
            .await
            {
                drop(leader);
                return BatchItemResult::Probed {
                    result: Box::new(result),
                    stored,
                    write_ledger: false,
                };
            }
            if ctx.cancel.is_cancelled() || budget.cancel.is_cancelled() {
                drop(leader);
                return BatchItemResult::CancelledWaiter;
            }
        }
        let probe_group = leader.probe_group().to_string();
        let (result, stored) = run_real_probe(
            &state,
            &config,
            &item,
            Some(&prepared),
            &prober,
            &runtime,
            &budget,
            &memo,
            &ctx,
            class,
            probe_group,
        )
        .await;
        record_host_entry(
            &memo,
            &item.candidate,
            config.as_ref(),
            &prepared,
            &result.outcome.measurement,
            result.measured_at,
            stored.complete,
        );
        if ctx.cancel.is_cancelled() || budget.cancel.is_cancelled() {
            state.probe_cache.abort_flight(leader);
            return BatchItemResult::Probed {
                result: Box::new(result),
                stored,
                write_ledger: false,
            };
        }
        let flight_outcome = FlightOutcome {
            measurement: stored.clone(),
            measured_at: result.measured_at,
            complete: stored.complete,
            probe_group: result.probe_group.clone(),
        };
        state
            .probe_cache
            .complete_flight(leader, flight_outcome, Instant::now(), result.cacheable);
        return BatchItemResult::Probed {
            result: Box::new(result),
            stored,
            write_ledger: true,
        };
    }

    let mut skip_cache = false;
    loop {
        if !skip_cache {
            if let Some((host_key, host_measurement, host_measured_at)) =
                host_reuse_entry(&memo, &item.candidate, config.as_ref(), &prepared)
            {
                // URL 缓存/现有 single-flight 结果优先于 Host 合并。
                match state
                    .probe_cache
                    .try_reuse_flight(key.clone(), required, Instant::now())
                {
                    Some(FlightTicket::Cached(cached)) => {
                        if let Some((result, stored)) =
                            cached_reuse_result(&config, &item, &cached, key.as_hex())
                        {
                            return BatchItemResult::Probed {
                                result: Box::new(result),
                                stored,
                                write_ledger: false,
                            };
                        }
                        state.probe_cache.mark_cached_hit_as_miss();
                        skip_cache = true;
                        continue;
                    }
                    Some(FlightTicket::Waiter(waiter)) => {
                        match state
                            .probe_cache
                            .wait_flight(waiter, ctx.cancel.clone())
                            .await
                        {
                            FlightAwait::Shared(shared) => {
                                let (result, stored) = shared_waiter_result(&config, &item, shared);
                                record_host_entry(
                                    &memo,
                                    &item.candidate,
                                    config.as_ref(),
                                    &prepared,
                                    &result.outcome.measurement,
                                    result.measured_at,
                                    stored.complete,
                                );
                                return BatchItemResult::Probed {
                                    result: Box::new(result),
                                    stored,
                                    write_ledger: true,
                                };
                            }
                            FlightAwait::Cancelled => return BatchItemResult::CancelledWaiter,
                            FlightAwait::Retry => {
                                if ctx.cancel.is_cancelled() || budget.cancel.is_cancelled() {
                                    return BatchItemResult::CancelledWaiter;
                                }
                                continue;
                            }
                        }
                    }
                    Some(FlightTicket::Leader(_)) => {
                        unreachable!("try_reuse_flight 不创建 leader")
                    }
                    None => {
                        if let Some((result, stored)) = host_reuse_probe(
                            &state,
                            &config,
                            &item,
                            &prepared,
                            &prober,
                            &runtime,
                            &budget,
                            &memo,
                            &ctx,
                            host_key,
                            host_measurement,
                            host_measured_at,
                        )
                        .await
                        {
                            return BatchItemResult::Probed {
                                result: Box::new(result),
                                stored,
                                write_ledger: false,
                            };
                        }
                        if ctx.cancel.is_cancelled() || budget.cancel.is_cancelled() {
                            return BatchItemResult::CancelledWaiter;
                        }
                        skip_cache = true;
                        continue;
                    }
                }
            }
        }
        let ticket = if skip_cache {
            state
                .probe_cache
                .join_flight_uncached(key.clone(), required)
        } else {
            state
                .probe_cache
                .join_flight(key.clone(), required, false, Instant::now())
        };
        match ticket {
            FlightTicket::Cached(cached) => {
                if let Some((result, stored)) =
                    cached_reuse_result(&config, &item, &cached, key.as_hex())
                {
                    return BatchItemResult::Probed {
                        result: Box::new(result),
                        stored,
                        write_ledger: false,
                    };
                }
                state.probe_cache.mark_cached_hit_as_miss();
                skip_cache = true;
            }
            FlightTicket::Leader(leader) => {
                let probe_group = leader.probe_group().to_string();
                let (result, stored) = run_real_probe(
                    &state,
                    &config,
                    &item,
                    Some(&prepared),
                    &prober,
                    &runtime,
                    &budget,
                    &memo,
                    &ctx,
                    class,
                    probe_group,
                )
                .await;
                record_host_entry(
                    &memo,
                    &item.candidate,
                    config.as_ref(),
                    &prepared,
                    &result.outcome.measurement,
                    result.measured_at,
                    stored.complete,
                );
                if ctx.cancel.is_cancelled() || budget.cancel.is_cancelled() {
                    state.probe_cache.abort_flight(leader);
                    return BatchItemResult::Probed {
                        result: Box::new(result),
                        stored,
                        write_ledger: false,
                    };
                }
                let flight_outcome = FlightOutcome {
                    measurement: stored.clone(),
                    measured_at: result.measured_at,
                    complete: stored.complete,
                    probe_group: result.probe_group.clone(),
                };
                state.probe_cache.complete_flight(
                    leader,
                    flight_outcome,
                    Instant::now(),
                    result.cacheable,
                );
                return BatchItemResult::Probed {
                    result: Box::new(result),
                    stored,
                    write_ledger: true,
                };
            }
            FlightTicket::Waiter(waiter) => {
                match state
                    .probe_cache
                    .wait_flight(waiter, ctx.cancel.clone())
                    .await
                {
                    FlightAwait::Shared(shared) => {
                        let (result, stored) = shared_waiter_result(&config, &item, shared);
                        record_host_entry(
                            &memo,
                            &item.candidate,
                            config.as_ref(),
                            &prepared,
                            &result.outcome.measurement,
                            result.measured_at,
                            stored.complete,
                        );
                        return BatchItemResult::Probed {
                            result: Box::new(result),
                            stored,
                            write_ledger: true,
                        };
                    }
                    FlightAwait::Cancelled => return BatchItemResult::CancelledWaiter,
                    FlightAwait::Retry => {
                        if ctx.cancel.is_cancelled() || budget.cancel.is_cancelled() {
                            return BatchItemResult::CancelledWaiter;
                        }
                    }
                }
            }
        }
    }
}

/// 执行一批探测并写入测量账本。不提交判定或配置。
#[allow(clippy::too_many_arguments)]
pub async fn probe_task(
    state: &Arc<AppState>,
    task: &Task,
    items: Vec<WorkItem>,
    prober: Arc<dyn Prober>,
    runtime: Arc<ProbeRuntime>,
    budget: Arc<TaskGroupBudget>,
    now: i64,
) -> ProbeOutcome {
    let state = state.clone();
    let ctx = ProbeContext::from_task(task);
    let all_pending_ids: Vec<i64> = items.iter().filter_map(|item| item.pending_id).collect();
    if ctx.cancel.is_cancelled() || budget.cancel.is_cancelled() {
        return ProbeOutcome {
            samples: Vec::new(),
            remaining_pending_ids: all_pending_ids,
            stop: StopReason::Cancelled,
            bytes: 0,
        };
    }
    if !all_pending_ids.is_empty() {
        let lease_until = now.saturating_add(LEASE_SECS);
        if let Err(error) = with_conn_tx(&state, |tx| {
            TaskStore::prepare_probe_tx(tx, &all_pending_ids, lease_until, now)
        }) {
            tracing::warn!(task_id = %ctx.task_id, %error, "写入探测租约失败");
        }
    }
    let pending_attempts = if all_pending_ids.is_empty() {
        HashMap::new()
    } else {
        state
            .task_store
            .pending_attempts(&all_pending_ids)
            .unwrap_or_else(|error| {
                tracing::warn!(task_id = %ctx.task_id, %error, "读取 pending 尝试次数失败");
                HashMap::new()
            })
    };
    let config = state.snapshot();
    let ffprobe_ready = if config.quality.ffprobe {
        state.ffprobe_ready().await
    } else {
        false
    };
    let probe_signature = ProbeSignature::from_config(&config, ffprobe_ready);
    let probe_fp = probe_fingerprint(&probe_signature);
    let concurrency = usize::try_from(config.quality.concurrency)
        .unwrap_or(1)
        .clamp(1, 32);
    let memo = Arc::new(Mutex::new(RunMemo::default()));
    let mut samples = Vec::new();
    let mut processed = 0usize;
    let mut batch_index = 0usize;
    let mut stop = StopReason::Done;
    while processed < items.len() {
        let pre = evaluate_stop_reason(&ctx, &budget, processed, items.len());
        if pre != StopReason::Done {
            stop = pre;
            break;
        }
        let want = concurrency.min(items.len() - processed).max(1);
        let granted = budget.reserve_channels(want);
        if granted == 0 {
            let reason = evaluate_stop_reason(&ctx, &budget, processed, items.len());
            stop = if reason == StopReason::Done {
                StopReason::Truncated
            } else {
                reason
            };
            break;
        }
        let batch_len = granted.min(items.len() - processed).max(1);
        let batch: Vec<WorkItem> = items[processed..processed + batch_len].to_vec();
        let futures = batch.iter().cloned().enumerate().map(|(index, item)| {
            let state = state.clone();
            let prober = prober.clone();
            let runtime = runtime.clone();
            let budget = budget.clone();
            let config = config.clone();
            let memo = memo.clone();
            let ctx = ctx.clone();
            let attempts = attempts_for(&item, &pending_attempts);
            async move {
                probe_batch_item(
                    state,
                    config,
                    item,
                    prober,
                    runtime,
                    budget,
                    memo,
                    ctx,
                    attempts,
                    now,
                    batch_index,
                    index,
                )
                .await
            }
        });
        let results = futures_util::future::join_all(futures).await;
        let batch_now = crate::schedule::now_epoch();
        let mut ledger_rows = Vec::new();
        let mut ledger_recovery = Vec::new();
        for (item, result) in batch.iter().zip(results) {
            match result {
                BatchItemResult::Reused(sample) => samples.push(*sample),
                BatchItemResult::CancelledWaiter => {}
                BatchItemResult::Probed {
                    result,
                    stored,
                    write_ledger,
                } => {
                    let result = *result;
                    let attempts = attempts_for(item, &pending_attempts);
                    let verdict = if result.outcome.verdict.reason == Reason::Unknown {
                        evaluate(&item.candidate.rules, &result.outcome.measurement)
                    } else {
                        result.outcome.verdict
                    };
                    let outcome_label =
                        sample_outcome(result.outcome.measurement.probe_error, &verdict);
                    // 实测样本必须带本次测量；账本写入失败时提交不得退回旧账本。
                    let measurement = (result.cached
                        || result.class == SampleClass::RealProbe
                        || matches!(
                            item.class,
                            WorkItemClass::ManualChannel | WorkItemClass::OrphanResult
                        ))
                    .then(|| stored.clone());
                    let sample_class = if item.class == WorkItemClass::OrphanResult {
                        SampleClass::OrphanResult
                    } else {
                        result.class
                    };
                    let sample_index = samples.len();
                    let upstream_fingerprint = if item.class == WorkItemClass::ManualChannel {
                        crate::quality::manual::sample_fingerprint(&config, &item.candidate)
                    } else {
                        String::new()
                    };
                    samples.push(SampleSummary {
                        slot: ctx.slot.clone(),
                        source_id: item.candidate.source_id.clone(),
                        incarnation: ctx.incarnation.clone(),
                        generation: ctx.generation,
                        pending_id: item.pending_id,
                        candidate_fingerprint: item.candidate_fingerprint.clone(),
                        gid: item.candidate.gid.clone(),
                        cid: item.candidate.cid.clone(),
                        source_key: item.candidate.source_key.clone(),
                        url_hash: item.candidate.url_hash.clone(),
                        upstream_fingerprint,
                        identity_key: item.identity_key.clone(),
                        guard_scope: ctx.guard_scope,
                        outcome: outcome_label,
                        class: sample_class,
                        measured_at: result.measured_at,
                        attempts,
                        probe_group: result.probe_group,
                        measurement,
                        invalid: false,
                        note: None,
                    });
                    let write_row = write_ledger
                        && !matches!(
                            item.class,
                            WorkItemClass::ManualChannel | WorkItemClass::OrphanResult
                        )
                        && !item.candidate.source_id.is_empty()
                        && !ctx.incarnation.is_empty();
                    if write_row {
                        if let Some(fingerprint) = item.candidate_fingerprint.clone() {
                            let rule = rule_hash(&item.candidate.rules, &probe_signature);
                            let encoded =
                                serde_json::to_string(&stored).unwrap_or_else(|_| "{}".to_string());
                            ledger_rows.push(LedgerRow {
                                source_id: item.candidate.source_id.clone(),
                                incarnation: ctx.incarnation.clone(),
                                candidate_fingerprint: fingerprint,
                                source_key: item.candidate.source_key.clone(),
                                url_hash: item.candidate.url_hash.clone(),
                                rule_hash: rule,
                                probe_fingerprint: probe_fp.clone(),
                                status: LedgerStatus::Measured,
                                attempts,
                                checked_at: result.measured_at,
                                next_check_at: 0,
                                measurement: encoded,
                            });
                            ledger_recovery.push((sample_index, stored.clone()));
                        }
                    }
                }
            }
        }
        let next_processed = processed + batch_len;
        let unprobed_pending_ids: Vec<i64> = items[next_processed..]
            .iter()
            .filter_map(|item| item.pending_id)
            .collect();
        let renew_due = batch_now.saturating_add(LEASE_SECS);
        let write_result = if ledger_rows.is_empty() && unprobed_pending_ids.is_empty() {
            Ok(())
        } else {
            with_conn_tx(&state, |tx| {
                for row in &ledger_rows {
                    TaskStore::ledger_put_tx(tx, row)?;
                }
                if !unprobed_pending_ids.is_empty() {
                    TaskStore::renew_lease_tx(tx, &unprobed_pending_ids, renew_due, batch_now)?;
                }
                Ok(())
            })
        };
        if let Err(error) = write_result {
            tracing::warn!(task_id = %ctx.task_id, %error, "写入探测测量失败");
            for (sample_index, stored) in ledger_recovery {
                samples[sample_index].measurement = Some(stored);
            }
        }
        processed = next_processed;
        batch_index += 1;
        if let SlotKey::Source(source_id) = &ctx.slot {
            if !source_id.is_empty() {
                state
                    .sources
                    .set_gate_progress(source_id, processed, items.len(), batch_now);
            }
        }
        let post = evaluate_stop_reason(&ctx, &budget, processed, items.len());
        if post != StopReason::Done {
            stop = post;
            break;
        }
    }
    let remaining_pending_ids: Vec<i64> = items[processed..]
        .iter()
        .filter_map(|item| item.pending_id)
        .collect();
    if stop != StopReason::Done
        && stop != StopReason::Cancelled
        && !remaining_pending_ids.is_empty()
    {
        let retry_now = crate::schedule::now_epoch();
        if let Err(error) = with_conn_tx(&state, |tx| {
            TaskStore::retry_pending_tx(tx, &remaining_pending_ids, retry_now, retry_now)
        }) {
            tracing::warn!(task_id = %ctx.task_id, %error, "回填剩余 pending 重试失败");
        }
    }
    ProbeOutcome {
        samples,
        remaining_pending_ids,
        stop,
        bytes: ctx.probed_bytes(),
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

    #[tokio::test]
    async fn probe_runtime_reconfigure_keeps_semaphores_when_capacity_unchanged() {
        let mut config = Config::default();
        config.quality.concurrency = 8;
        config.quality.ffprobe_sample_kb = 2048;
        config.quality.probe_concurrency = 2;
        let runtime = ProbeRuntime::new(&config);
        let probes_before = runtime.probes_arc();
        let captures_before = runtime.captures_arc();
        let ffprobes_before = runtime.ffprobes_arc();
        assert_eq!(captures_before.available_permits(), 4);
        let held = runtime.acquire_probe().await;

        config.quality.probe_mode = "full".into();
        config.quality.timeout_secs = 30;
        config.quality.schedule = "cron".into();
        config.quality.cron = "0 0 * * *".into();
        runtime.reconfigure(&config);
        assert!(Arc::ptr_eq(&probes_before, &runtime.probes_arc()));
        assert!(Arc::ptr_eq(&captures_before, &runtime.captures_arc()));
        assert!(Arc::ptr_eq(&ffprobes_before, &runtime.ffprobes_arc()));
        assert_eq!(
            runtime.probes_arc().available_permits(),
            7,
            "已占用许可仍阻挡新申请"
        );
        let second = runtime
            .probes_arc()
            .try_acquire_owned()
            .expect("剩余许可可申请");
        let third = runtime
            .probes_arc()
            .try_acquire_owned()
            .expect("剩余许可可申请");
        assert_eq!(runtime.probes_arc().available_permits(), 5);
        drop(second);
        drop(third);
        drop(held);
        assert_eq!(runtime.probes_arc().available_permits(), 8);

        config.quality.ffprobe_sample_kb = 4096;
        runtime.reconfigure(&config);
        assert!(!Arc::ptr_eq(&captures_before, &runtime.captures_arc()));
        assert_eq!(
            runtime.captures_arc().available_permits(),
            2,
            "样本容量变化减少采集许可"
        );

        let ffprobes_after_capture = runtime.ffprobes_arc();
        config.quality.probe_concurrency = 3;
        runtime.reconfigure(&config);
        assert!(!Arc::ptr_eq(
            &ffprobes_after_capture,
            &runtime.ffprobes_arc()
        ));
        assert_eq!(runtime.ffprobes_arc().available_permits(), 3);

        config.quality.concurrency = 2;
        runtime.reconfigure(&config);
        assert_eq!(runtime.probes_arc().available_permits(), 2);
        assert_eq!(runtime.captures_arc().available_permits(), 2);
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

    #[test]
    fn task_group_budget_reserve_channels_is_atomic_under_concurrency() {
        let mut config = Config::default();
        config.quality.max_channels_per_run = 5;
        let budget = Arc::new(TaskGroupBudget::from_config(
            &config,
            CancelFlag::new(),
            CancelFlag::new(),
        ));
        let barrier = Arc::new(std::sync::Barrier::new(12));
        let handles: Vec<_> = (0..12)
            .map(|_| {
                let budget = budget.clone();
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    barrier.wait();
                    budget.reserve_channels(2)
                })
            })
            .collect();
        let total: usize = handles
            .into_iter()
            .map(|handle| handle.join().expect("并发预留线程"))
            .sum();
        assert_eq!(total, 5, "并发预留总成功数必须恰为共享上限");
        assert_eq!(budget.reserved_channels.load(Ordering::SeqCst), 5);
        assert!(budget.channels_exhausted());
        assert_eq!(budget.reserve_channels(1), 0, "耗尽后不得超发");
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

    struct PanicParentRunner {
        state: Weak<AppState>,
        after_calls: Arc<AtomicUsize>,
    }

    #[async_trait::async_trait]
    impl TaskRunner for PanicParentRunner {
        async fn run(&self, _dispatched: DispatchedTask) -> TaskReport {
            panic!("测试子任务崩溃");
        }

        async fn after_finish(&self, outcome: &FinishOutcome, queue: &Arc<QualityQueue>) {
            self.after_calls.fetch_add(1, Ordering::SeqCst);
            let runner = RealTaskRunner {
                state: self.state.clone(),
            };
            runner.after_finish(outcome, queue).await;
        }
    }

    #[tokio::test]
    async fn worker_panic_on_parent_child_commits_parent_terminal_state() {
        let fixture = DetectFixture::new(detect_config());
        let queue = fixture.state.quality_queue.clone();
        let slot = SlotKey::Source("s1".into());
        let run_id = format!("run-panic-{}", uuid::Uuid::new_v4());
        let parent = crate::quality::queue::ParentRun {
            run_id: run_id.clone(),
            trigger: crate::quality::engine::RunTrigger::Schedule,
            scope: crate::quality::state::RunScope::Source("s1".into()),
            kind: ParentKind::Periodic,
            state: ParentState::Queued,
            cancel: CancelFlag::new(),
            created_at: fixture.now,
            started_at: None,
            finished_at: None,
            children: std::collections::BTreeMap::new(),
            stats: TaskStats::default(),
            bypass_cache: false,
            include_not_due: false,
            measure_only: false,
        };
        queue.register_parent(parent, vec![slot.clone()], fixture.now);
        let after_calls = Arc::new(AtomicUsize::new(0));
        let runner = Arc::new(PanicParentRunner {
            state: Arc::downgrade(&fixture.state),
            after_calls: after_calls.clone(),
        });
        let pool = WorkerPool::start(queue.clone(), runner, 1);
        wait_until(|| {
            queue
                .parent_snapshot(&run_id, crate::schedule::now_epoch())
                .is_some_and(|snapshot| snapshot.state == ParentState::Done)
                && after_calls.load(Ordering::SeqCst) == 1
        })
        .await;
        let snapshot = queue
            .parent_snapshot(&run_id, fixture.now)
            .expect("父运行存在");
        assert_eq!(
            snapshot.state,
            ParentState::Done,
            "最后一个子任务崩溃后父运行必须提交并进入终态"
        );
        assert_eq!(snapshot.children.len(), 1);
        assert_eq!(
            snapshot.children[0].state,
            crate::quality::queue::ChildTaskState::Failed
        );
        assert_eq!(
            after_calls.load(Ordering::SeqCst),
            1,
            "after_finish 只调用一次"
        );
        assert!(!queue.slot_busy(&slot), "崩溃槽必须释放");
        pool.stop();
        wait_until(|| pool.current_workers() == 0).await;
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

    use crate::{
        config::model::{Channel, Group, PlaylistSource, QualityOverride},
        quality::{
            identity::{self, PendingKind, PENDING_PAYLOAD_VERSION},
            queue::{SampleClass, SampleOutcome, SampleSummary},
            rules::{Measurement, Verdict},
            task_store::{
                GuardScope, LedgerRow, LedgerStatus, NewPending, PendingPayload, PendingState,
                SourceState, StoredMeasurement, TaskStore, LEASE_SECS,
            },
        },
        subscription::{PlannedChannel, PlannedGroup},
    };

    type LeaseSnapshot = Option<(LedgerStatus, i64, PendingState, i64)>;

    struct ProbeFixture {
        state: Arc<AppState>,
        dir: std::path::PathBuf,
        config: Arc<Config>,
        source: PlaylistSource,
        now: i64,
    }

    impl ProbeFixture {
        fn new(concurrency: u32) -> Self {
            Self::new_with(concurrency, |_| {})
        }

        fn new_cached(concurrency: u32) -> Self {
            Self::new_with(concurrency, |config| {
                config.quality.probe_cache_enabled = true;
                config.quality.probe_cache_ttl_secs = 120;
                config.quality.probe_cache_max_entries = 2048;
            })
        }

        fn new_with(concurrency: u32, patch: impl FnOnce(&mut Config)) -> Self {
            let dir =
                std::env::temp_dir().join(format!("tvb-worker-probe-{}", uuid::Uuid::new_v4()));
            let mut config = Config::default();
            config.cache.disk_path = dir.join("cache").to_string_lossy().into_owned();
            config.quality.enabled = true;
            config.quality.probe_mode = "reachability".into();
            config.quality.concurrency = concurrency;
            config.quality.interval_hours = 6;
            config.playlist.sources.push(PlaylistSource {
                id: "s1".into(),
                enabled: true,
                mode: "sync".into(),
                ..PlaylistSource::default()
            });
            patch(&mut config);
            let state = Arc::new(
                AppState::new(
                    dir.join("tvb.db"),
                    config,
                    Arc::new(crate::logging::RingBuffer::default()),
                )
                .expect("创建测试状态"),
            );
            let config = state.snapshot();
            let source = config
                .playlist
                .sources
                .iter()
                .find(|source| source.id == "s1")
                .expect("测试源")
                .clone();
            let now = crate::schedule::now_epoch();
            Self {
                state,
                dir,
                config,
                source,
                now,
            }
        }

        fn tx<T>(
            &self,
            run: impl FnOnce(&rusqlite::Transaction<'_>) -> anyhow::Result<T>,
        ) -> anyhow::Result<T> {
            let mut conn = self
                .state
                .conn
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            let tx = conn.transaction()?;
            let value = run(&tx)?;
            tx.commit()?;
            Ok(value)
        }

        fn seed_source_state(&self) -> SourceState {
            let config = self.state.snapshot();
            let source = config
                .playlist
                .sources
                .iter()
                .find(|source| source.id == "s1")
                .expect("测试源");
            let row = SourceState {
                source_id: "s1".into(),
                incarnation: "inc".into(),
                generation: 1,
                plan_hash: identity::plan_hash(&config, source),
                resync_due: 0,
                recovery_attempts: 0,
                recovery_next_due: 0,
                updated_at: self.now,
            };
            self.tx(|tx| TaskStore::put_source_state_tx(tx, &row))
                .expect("写入源状态");
            row
        }

        fn seed_pending(&self, rows: &[NewPending]) -> Vec<crate::quality::task_store::PendingRow> {
            {
                let mut conn = self
                    .state
                    .conn
                    .lock()
                    .unwrap_or_else(|error| error.into_inner());
                let tx = conn.transaction().expect("事务");
                TaskStore::replace_source_pending_tx(&tx, "s1", rows).expect("写入 pending");
                tx.commit().expect("提交");
            }
            self.state
                .task_store
                .pending_for_source("s1")
                .expect("查询 pending")
        }

        fn work_items(&self, rows: &[crate::quality::task_store::PendingRow]) -> Vec<WorkItem> {
            match build_admission_work(&self.config, &self.source, rows, None, false)
                .expect("构造工作项")
            {
                AdmissionWork::Items(items) => items,
                AdmissionWork::NeedsResync => panic!("测试工作项不应需要重新同步"),
            }
        }

        fn task(&self) -> Task {
            Task::admission_sync(
                SlotKey::Source("s1".into()),
                "s1",
                "inc",
                1,
                None,
                false,
                self.now,
            )
        }

        fn budget(&self, task: &Task) -> Arc<TaskGroupBudget> {
            Arc::new(TaskGroupBudget::from_config(
                &self.config,
                task.cancel.clone(),
                task.yield_requested.clone(),
            ))
        }

        fn put_ledger(&self, row: &LedgerRow) {
            {
                let mut conn = self
                    .state
                    .conn
                    .lock()
                    .unwrap_or_else(|error| error.into_inner());
                let tx = conn.transaction().expect("事务");
                TaskStore::ledger_put_tx(&tx, row).expect("写入账本");
                tx.commit().expect("提交");
            }
        }
    }

    impl Drop for ProbeFixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn new_pending(key: &str, url: &str, attempts: u32, guard_scope: GuardScope) -> NewPending {
        let payload = PendingPayload {
            channel: PlannedChannel {
                key: key.into(),
                id_base: key.into(),
                name: format!("频道{key}"),
                source_name: format!("频道{key}"),
                rule_key: key.into(),
                output_hidden: false,
                match_rule: String::new(),
                url: url.into(),
                source_group: "体育".into(),
                target: "group:体育".into(),
                tvg_id: None,
                tvg_name: None,
                tvg_logo: None,
                headers: Vec::new(),
                dash: false,
            },
            group: PlannedGroup {
                original: "体育".into(),
                target: "group:体育".into(),
                name: "体育".into(),
                merge_id: String::new(),
                count: 1,
                quality: None,
            },
        };
        NewPending {
            source_id: "s1".into(),
            incarnation: "inc".into(),
            generation: 1,
            kind: PendingKind::New,
            existing_gid: String::new(),
            existing_cid: String::new(),
            existing_key: String::new(),
            existing_url_hash: String::new(),
            planned_key: key.into(),
            candidate_fingerprint: format!("pending-{key}"),
            payload_version: PENDING_PAYLOAD_VERSION,
            payload: serde_json::to_string(&payload).expect("序列化载荷"),
            plan_hash: String::new(),
            state: PendingState::AwaitingProbe,
            attempts,
            guard_scope,
            next_due: 0,
        }
    }

    fn fixture_pending(fixture: &ProbeFixture, key: &str, url: &str) -> NewPending {
        let mut row = new_pending(key, url, 0, GuardScope::Source);
        row.plan_hash = identity::plan_hash(&fixture.config, &fixture.source);
        row
    }

    #[allow(clippy::too_many_arguments)]
    fn url_change_pending(
        fixture: &ProbeFixture,
        planned_key: &str,
        new_url: &str,
        group_name: &str,
        gid: &str,
        cid: &str,
        old_key: &str,
        old_url: &str,
    ) -> NewPending {
        let payload = PendingPayload {
            channel: PlannedChannel {
                key: planned_key.into(),
                id_base: planned_key.into(),
                name: format!("新频道{planned_key}"),
                source_name: format!("新频道{planned_key}"),
                rule_key: planned_key.into(),
                output_hidden: false,
                match_rule: String::new(),
                url: new_url.into(),
                source_group: group_name.into(),
                target: format!("group:{group_name}"),
                tvg_id: None,
                tvg_name: None,
                tvg_logo: None,
                headers: Vec::new(),
                dash: false,
            },
            group: PlannedGroup {
                original: group_name.into(),
                target: format!("group:{group_name}"),
                name: group_name.into(),
                merge_id: String::new(),
                count: 1,
                quality: None,
            },
        };
        NewPending {
            source_id: "s1".into(),
            incarnation: "inc".into(),
            generation: 1,
            kind: PendingKind::UrlChange,
            existing_gid: gid.into(),
            existing_cid: cid.into(),
            existing_key: old_key.into(),
            existing_url_hash: url_hash_hex(old_url),
            planned_key: planned_key.into(),
            candidate_fingerprint: format!("pending-{planned_key}"),
            payload_version: PENDING_PAYLOAD_VERSION,
            payload: serde_json::to_string(&payload).expect("序列化载荷"),
            plan_hash: identity::plan_hash(&fixture.config, &fixture.source),
            state: PendingState::AwaitingProbe,
            attempts: 0,
            guard_scope: GuardScope::Source,
            next_due: 0,
        }
    }

    async fn prepared_flight(
        fixture: &ProbeFixture,
        item: &WorkItem,
    ) -> (ProbeCacheKey, Capabilities, PreparedProbe) {
        let prepared = gate::prepare_probe(
            &fixture.state,
            fixture.config.as_ref(),
            &item.candidate,
            resolve_upstream_for(item),
        )
        .await;
        let (key, required) = probe_flight_key(&item.candidate, &prepared);
        (key, required, prepared)
    }

    fn seed_cached_measurement(
        fixture: &ProbeFixture,
        key: ProbeCacheKey,
        required: Capabilities,
        mode: probe::ProbeMode,
        measurement: StoredMeasurement,
        measured_at: i64,
    ) {
        let cached = crate::quality::cache::CachedProbe {
            measurement,
            mode,
            capabilities: required,
            measured_at,
            complete: true,
        };
        assert!(fixture.state.probe_cache.put(
            key,
            cached,
            Instant::now(),
            fixture.state.probe_cache.epoch(),
        ));
    }

    type ProbeHook = Arc<dyn Fn(usize) + Send + Sync>;

    struct FakeProber {
        calls: AtomicUsize,
        active: AtomicUsize,
        max_active: AtomicUsize,
        barrier: Option<Arc<tokio::sync::Barrier>>,
        hook: Option<ProbeHook>,
        bytes: u64,
        fail: bool,
        speed_mib: f64,
        speed_by_call: Option<Vec<f64>>,
        ffprobe_skipped: bool,
        delay_ms: u64,
        delay_by_call: Option<Vec<u32>>,
    }

    impl FakeProber {
        fn new() -> Self {
            Self {
                calls: AtomicUsize::new(0),
                active: AtomicUsize::new(0),
                max_active: AtomicUsize::new(0),
                barrier: None,
                hook: None,
                bytes: 1024,
                fail: false,
                speed_mib: 5.0,
                speed_by_call: None,
                ffprobe_skipped: false,
                delay_ms: 0,
                delay_by_call: None,
            }
        }
    }

    #[async_trait::async_trait]
    impl Prober for FakeProber {
        async fn probe(&self, _state: &Arc<AppState>, request: ProbeRequest) -> CandidateOutcome {
            let call = self.calls.fetch_add(1, Ordering::SeqCst);
            let active = self.active.fetch_add(1, Ordering::SeqCst) + 1;
            self.max_active.fetch_max(active, Ordering::SeqCst);
            if let Some(barrier) = &self.barrier {
                barrier.wait().await;
            }
            if let Some(hook) = &self.hook {
                hook(call);
            }
            if self.delay_ms > 0 {
                tokio::time::sleep(Duration::from_millis(self.delay_ms)).await;
            }
            tokio::task::yield_now().await;
            let measurement = if self.fail {
                Measurement {
                    reachable: false,
                    probe_error: false,
                    http_status: None,
                    delay_ms: None,
                    speed_mib: None,
                    width: None,
                    height: None,
                    error: Some("连接失败".into()),
                }
            } else {
                let speed_mib = self
                    .speed_by_call
                    .as_ref()
                    .and_then(|speeds| speeds.get(call).or_else(|| speeds.last()))
                    .copied()
                    .unwrap_or(self.speed_mib);
                let delay_ms = self
                    .delay_by_call
                    .as_ref()
                    .and_then(|delays| delays.get(call).or_else(|| delays.last()))
                    .copied()
                    .unwrap_or(12);
                Measurement {
                    reachable: true,
                    probe_error: false,
                    http_status: Some(200),
                    delay_ms: Some(delay_ms),
                    speed_mib: Some(speed_mib),
                    width: None,
                    height: None,
                    error: None,
                }
            };
            let verdict = evaluate(&request.candidate.rules, &measurement);
            self.active.fetch_sub(1, Ordering::SeqCst);
            CandidateOutcome {
                candidate: request.candidate,
                measurement,
                verdict,
                bytes: self.bytes,
                duration_ms: 1,
                ffprobe_skipped: self.ffprobe_skipped,
            }
        }
    }

    async fn run_probe(
        fixture: &ProbeFixture,
        items: Vec<WorkItem>,
        task: &Task,
        budget: Arc<TaskGroupBudget>,
        fake: Arc<FakeProber>,
    ) -> ProbeOutcome {
        run_probe_with_now(fixture, items, task, budget, fake, fixture.now).await
    }

    async fn run_probe_with_now(
        fixture: &ProbeFixture,
        items: Vec<WorkItem>,
        task: &Task,
        budget: Arc<TaskGroupBudget>,
        fake: Arc<FakeProber>,
        now: i64,
    ) -> ProbeOutcome {
        let prober: Arc<dyn Prober> = fake;
        tokio::time::timeout(
            Duration::from_secs(10),
            probe_task(
                &fixture.state,
                task,
                items,
                prober,
                fixture.state.probe_runtime.clone(),
                budget,
                now,
            ),
        )
        .await
        .expect("probe_task 超时")
    }

    #[tokio::test]
    async fn probe_task_reaches_but_never_exceeds_global_concurrency() {
        let fixture = ProbeFixture::new(2);
        let rows = fixture.seed_pending(&[
            new_pending("k1", "http://up/1.m3u8", 0, GuardScope::Source),
            new_pending("k2", "http://up/2.m3u8", 0, GuardScope::Source),
            new_pending("k3", "http://up/3.m3u8", 0, GuardScope::Source),
            new_pending("k4", "http://up/4.m3u8", 0, GuardScope::Source),
        ]);
        let items = fixture.work_items(&rows);
        let task = fixture.task();
        let budget = fixture.budget(&task);
        let mut fake = FakeProber::new();
        fake.barrier = Some(Arc::new(tokio::sync::Barrier::new(2)));
        let fake = Arc::new(fake);
        let outcome = run_probe(&fixture, items, &task, budget, fake.clone()).await;
        assert_eq!(
            fake.max_active.load(Ordering::SeqCst),
            2,
            "必须达到且不超过全局并发"
        );
        assert_eq!(fake.calls.load(Ordering::SeqCst), 4);
        assert_eq!(outcome.samples.len(), 4);
        assert_eq!(outcome.stop, StopReason::Done);
        assert!(outcome.remaining_pending_ids.is_empty());
        let mut groups: Vec<String> = outcome
            .samples
            .iter()
            .map(|sample| sample.probe_group.clone())
            .collect();
        groups.sort();
        groups.dedup();
        assert_eq!(groups.len(), 4, "每个真实探测必须使用独立 probe_group");
    }

    #[tokio::test]
    async fn probe_task_writes_measured_ledger_and_renews_lease() {
        let fixture = ProbeFixture::new(1);
        let rows = fixture.seed_pending(&[
            new_pending("k1", "http://up/1.m3u8", 0, GuardScope::Source),
            new_pending("k2", "http://up/2.m3u8", 2, GuardScope::Source),
        ]);
        let items = fixture.work_items(&rows);
        let fingerprints: Vec<String> = items
            .iter()
            .map(|item| item.candidate_fingerprint.clone().expect("指纹"))
            .collect();
        let task = fixture.task();
        let budget = fixture.budget(&task);
        let snapshot_state = fixture.state.clone();
        let snapshot: Arc<Mutex<LeaseSnapshot>> = Arc::new(Mutex::new(None));
        let snapshot_writer = snapshot.clone();
        let first_fp = fingerprints[0].clone();
        let mut fake = FakeProber::new();
        fake.hook = Some(Arc::new(move |call| {
            if call != 1 {
                return;
            }
            let ledger = snapshot_state
                .task_store
                .ledger_get("s1", "inc", &first_fp)
                .expect("查询账本")
                .expect("第一批测量行");
            let pending = snapshot_state
                .task_store
                .pending_for_source("s1")
                .expect("查询 pending");
            let remaining = pending
                .iter()
                .find(|row| row.planned_key == "k2")
                .expect("k2");
            *snapshot_writer
                .lock()
                .unwrap_or_else(|error| error.into_inner()) = Some((
                ledger.status,
                ledger.checked_at,
                remaining.state,
                remaining.next_due,
            ));
        }));
        let fake = Arc::new(fake);
        let config_before = serde_json::to_value(fixture.state.snapshot().as_ref()).expect("配置");
        let outcome = run_probe(&fixture, items, &task, budget, fake.clone()).await;
        assert_eq!(outcome.stop, StopReason::Done);
        assert_eq!(outcome.samples.len(), 2);
        let captured = snapshot
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .expect("第一批后快照");
        assert_eq!(captured.0, LedgerStatus::Measured);
        assert_eq!(captured.2, PendingState::AwaitingProbe);
        assert!(
            (captured.3 - captured.1 - LEASE_SECS).abs() <= 2,
            "剩余 pending 租约必须以测量时间续期 180 秒: {captured:?}"
        );
        for (fingerprint, (key, attempts)) in fingerprints.iter().zip([("k1", 0u32), ("k2", 2u32)])
        {
            let row = fixture
                .state
                .task_store
                .ledger_get("s1", "inc", fingerprint)
                .expect("查询账本")
                .expect("测量行");
            let sample = outcome
                .samples
                .iter()
                .find(|sample| sample.source_key == key)
                .expect("对应样本");
            assert_eq!(row.status, LedgerStatus::Measured);
            assert_eq!(row.attempts, attempts);
            assert_eq!(row.source_key, key);
            assert_eq!(row.next_check_at, 0);
            assert_eq!(row.checked_at, sample.measured_at);
            assert!(row.checked_at >= fixture.now, "测量时间必须取当前 epoch");
        }
        let pending = fixture
            .state
            .task_store
            .pending_for_source("s1")
            .expect("查询 pending");
        assert!(pending
            .iter()
            .all(|row| row.state == PendingState::AwaitingProbe));
        let config_after = serde_json::to_value(fixture.state.snapshot().as_ref()).expect("配置");
        assert_eq!(config_before, config_after, "探测阶段不得改配置");
        let result_count: i64 = {
            let conn = fixture
                .state
                .conn
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            conn.query_row("SELECT COUNT(*) FROM quality_results", [], |row| {
                row.get::<_, i64>(0)
            })
            .expect("结果计数")
        };
        assert_eq!(result_count, 0, "探测阶段不得写结果");
    }

    type LeasePairSnapshot = Option<((i64, i64), (i64, i64))>;

    #[tokio::test]
    async fn probe_task_renews_only_unprobed_pending_leases() {
        let fixture = ProbeFixture::new(1);
        let rows = fixture.seed_pending(&[
            new_pending("k1", "http://up/1.m3u8", 0, GuardScope::Source),
            new_pending("k2", "http://up/2.m3u8", 0, GuardScope::Source),
        ]);
        let items = fixture.work_items(&rows);
        let task = fixture.task();
        let budget = fixture.budget(&task);
        // 初始时间比当前时间早 100 秒，便于区分初始租约与续租。
        let start_now = fixture.now - 100;
        let snapshot_state = fixture.state.clone();
        let snapshot: Arc<Mutex<LeasePairSnapshot>> = Arc::new(Mutex::new(None));
        let snapshot_writer = snapshot.clone();
        let mut fake = FakeProber::new();
        fake.hook = Some(Arc::new(move |call| {
            if call != 1 {
                return;
            }
            let pending = snapshot_state
                .task_store
                .pending_for_source("s1")
                .expect("查询 pending");
            let k1 = pending
                .iter()
                .find(|row| row.planned_key == "k1")
                .expect("k1");
            let k2 = pending
                .iter()
                .find(|row| row.planned_key == "k2")
                .expect("k2");
            *snapshot_writer
                .lock()
                .unwrap_or_else(|error| error.into_inner()) =
                Some(((k1.next_due, k1.updated_at), (k2.next_due, k2.updated_at)));
        }));
        let fake = Arc::new(fake);
        let outcome =
            run_probe_with_now(&fixture, items, &task, budget, fake.clone(), start_now).await;
        assert_eq!(outcome.stop, StopReason::Done);
        assert_eq!(outcome.samples.len(), 2);

        let ((k1_due, k1_updated), (k2_due_batch1, k2_updated_batch1)) = snapshot
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .expect("第一批后快照");
        assert_eq!(k1_due, start_now + LEASE_SECS, "已探测行租约必须保持初始值");
        assert_eq!(k1_updated, start_now, "已探测行 updated_at 不得刷新");
        assert_eq!(
            k2_due_batch1 - k2_updated_batch1,
            LEASE_SECS,
            "未探测行续租到期必须为当前时间 + 180 秒"
        );
        assert!(
            k2_updated_batch1 >= fixture.now - 2,
            "未探测行 updated_at 必须为当前时间"
        );
        assert!(
            k2_due_batch1 > k1_due + 50,
            "未探测行续租必须晚于已探测行的旧租约"
        );

        // 最后一批没有未探测行：k2 保持第一批续租值，不被再次刷新。
        let pending = fixture
            .state
            .task_store
            .pending_for_source("s1")
            .expect("查询 pending");
        let k1 = pending
            .iter()
            .find(|row| row.planned_key == "k1")
            .expect("k1");
        let k2 = pending
            .iter()
            .find(|row| row.planned_key == "k2")
            .expect("k2");
        assert_eq!((k1.next_due, k1.updated_at), (k1_due, k1_updated));
        assert_eq!(
            (k2.next_due, k2.updated_at),
            (k2_due_batch1, k2_updated_batch1)
        );
    }

    #[tokio::test]
    async fn probe_task_cancel_keeps_pending_and_measurements() {
        // 缓存关闭路径：取消后保留已探测项的测量账本行。
        let fixture = ProbeFixture::new_with(1, |config| {
            config.quality.probe_cache_enabled = false;
        });
        let rows = fixture.seed_pending(&[
            new_pending("k1", "http://up/1.m3u8", 0, GuardScope::Source),
            new_pending("k2", "http://up/2.m3u8", 0, GuardScope::Source),
        ]);
        let items = fixture.work_items(&rows);
        let fingerprints: Vec<String> = items
            .iter()
            .map(|item| item.candidate_fingerprint.clone().expect("指纹"))
            .collect();
        let task = fixture.task();
        let cancel = task.cancel.clone();
        let mut fake = FakeProber::new();
        fake.hook = Some(Arc::new(move |call| {
            if call == 0 {
                cancel.cancel();
            }
        }));
        let fake = Arc::new(fake);
        let budget = fixture.budget(&task);
        let outcome = run_probe(&fixture, items, &task, budget, fake.clone()).await;
        assert_eq!(outcome.stop, StopReason::Cancelled);
        assert_eq!(outcome.samples.len(), 1);
        assert_eq!(outcome.remaining_pending_ids, vec![rows[1].id]);
        assert_eq!(fake.calls.load(Ordering::SeqCst), 1);
        let ledger = fixture
            .state
            .task_store
            .ledger_get("s1", "inc", &fingerprints[0])
            .expect("查询账本")
            .expect("已探测项测量行");
        assert_eq!(ledger.status, LedgerStatus::Measured);
        assert!(fixture
            .state
            .task_store
            .ledger_get("s1", "inc", &fingerprints[1])
            .expect("查询账本")
            .is_none());
        let pending = fixture
            .state
            .task_store
            .pending_for_source("s1")
            .expect("查询 pending");
        assert!(
            pending
                .iter()
                .all(|row| row.state == PendingState::AwaitingProbe),
            "取消不得改剩余 pending 状态"
        );
    }

    #[tokio::test]
    async fn cached_probe_task_cancel_aborts_flight_without_ledger() {
        let fixture = ProbeFixture::new_cached(1);
        let rows = fixture.seed_pending(&[
            new_pending("k1", "http://up/1.m3u8", 0, GuardScope::Source),
            new_pending("k2", "http://up/2.m3u8", 0, GuardScope::Source),
        ]);
        let items = fixture.work_items(&rows);
        let fingerprints: Vec<String> = items
            .iter()
            .map(|item| item.candidate_fingerprint.clone().expect("指纹"))
            .collect();
        let task = fixture.task();
        let cancel = task.cancel.clone();
        let mut fake = FakeProber::new();
        fake.hook = Some(Arc::new(move |call| {
            if call == 0 {
                cancel.cancel();
            }
        }));
        let fake = Arc::new(fake);
        let budget = fixture.budget(&task);
        let outcome = run_probe(&fixture, items, &task, budget, fake.clone()).await;
        assert_eq!(outcome.stop, StopReason::Cancelled);
        assert_eq!(outcome.samples.len(), 1);
        assert_eq!(outcome.remaining_pending_ids, vec![rows[1].id]);
        assert_eq!(fake.calls.load(Ordering::SeqCst), 1);
        assert!(
            fixture
                .state
                .task_store
                .ledger_get("s1", "inc", &fingerprints[0])
                .expect("查询账本")
                .is_none(),
            "缓存路径取消中止在途探测，不写账本"
        );
        assert_eq!(
            fixture.state.probe_cache.stats().entries,
            0,
            "取消的探测不写入缓存"
        );
        let pending = fixture
            .state
            .task_store
            .pending_for_source("s1")
            .expect("查询 pending");
        assert!(
            pending
                .iter()
                .all(|row| row.state == PendingState::AwaitingProbe),
            "取消不得改剩余 pending 状态"
        );
    }

    #[tokio::test]
    async fn probe_task_yield_sets_remaining_pending_retry() {
        let fixture = ProbeFixture::new(1);
        let rows = fixture.seed_pending(&[
            new_pending("k1", "http://up/1.m3u8", 0, GuardScope::Source),
            new_pending("k2", "http://up/2.m3u8", 3, GuardScope::All),
        ]);
        let items = fixture.work_items(&rows);
        let task = fixture.task();
        let yield_flag = task.yield_requested.clone();
        let mut fake = FakeProber::new();
        fake.hook = Some(Arc::new(move |call| {
            if call == 0 {
                yield_flag.cancel();
            }
        }));
        let fake = Arc::new(fake);
        let budget = fixture.budget(&task);
        let outcome = run_probe(&fixture, items, &task, budget, fake.clone()).await;
        assert_eq!(outcome.stop, StopReason::Yielded);
        assert_eq!(outcome.samples.len(), 1);
        assert_eq!(outcome.remaining_pending_ids, vec![rows[1].id]);
        let pending = fixture
            .state
            .task_store
            .pending_for_source("s1")
            .expect("查询 pending");
        let first = pending
            .iter()
            .find(|row| row.planned_key == "k1")
            .expect("k1");
        let second = pending
            .iter()
            .find(|row| row.planned_key == "k2")
            .expect("k2");
        assert_eq!(second.state, PendingState::AwaitingRetry);
        assert!(
            (second.next_due - fixture.now).abs() <= 2,
            "让出后剩余行 next_due 必须为当前时间"
        );
        assert_eq!(second.attempts, 3, "让出不得改 attempts");
        assert_eq!(second.guard_scope, GuardScope::All, "让出不得改 guard 范围");
        assert_eq!(first.state, PendingState::AwaitingProbe);
    }

    #[tokio::test]
    async fn probe_task_soft_budget_and_hard_timeout_stop_probing() {
        // 软预算已过：直接停止并回填剩余 pending。
        {
            let fixture = ProbeFixture::new(1);
            let rows = fixture.seed_pending(&[
                new_pending("k1", "http://up/1.m3u8", 0, GuardScope::Source),
                new_pending("k2", "http://up/2.m3u8", 0, GuardScope::Source),
            ]);
            let items = fixture.work_items(&rows);
            let task = fixture.task();
            let mut budget = TaskGroupBudget::from_config(
                &fixture.config,
                task.cancel.clone(),
                task.yield_requested.clone(),
            );
            budget.soft_deadline = Some(Instant::now() - Duration::from_secs(1));
            let fake = Arc::new(FakeProber::new());
            let outcome = run_probe(&fixture, items, &task, Arc::new(budget), fake.clone()).await;
            assert_eq!(outcome.stop, StopReason::SoftBudget);
            assert_eq!(outcome.samples.len(), 0);
            assert_eq!(fake.calls.load(Ordering::SeqCst), 0);
            assert_eq!(outcome.remaining_pending_ids, vec![rows[0].id, rows[1].id]);
            let pending = fixture
                .state
                .task_store
                .pending_for_source("s1")
                .expect("查询 pending");
            assert!(pending
                .iter()
                .all(|row| row.state == PendingState::AwaitingRetry));
            assert!(pending
                .iter()
                .all(|row| (row.next_due - fixture.now).abs() <= 2));
        }
        // 硬超时已过：TimedOut。
        {
            let fixture = ProbeFixture::new(1);
            let rows = fixture.seed_pending(&[
                new_pending("k1", "http://up/1.m3u8", 0, GuardScope::Source),
                new_pending("k2", "http://up/2.m3u8", 0, GuardScope::Source),
            ]);
            let items = fixture.work_items(&rows);
            let task = fixture.task();
            let mut budget = TaskGroupBudget::from_config(
                &fixture.config,
                task.cancel.clone(),
                task.yield_requested.clone(),
            );
            budget.hard_deadline = Instant::now() - Duration::from_secs(1);
            let fake = Arc::new(FakeProber::new());
            let outcome = run_probe(&fixture, items, &task, Arc::new(budget), fake.clone()).await;
            assert_eq!(outcome.stop, StopReason::TimedOut);
            assert_eq!(outcome.samples.len(), 0);
            assert_eq!(outcome.remaining_pending_ids, vec![rows[0].id, rows[1].id]);
            let pending = fixture
                .state
                .task_store
                .pending_for_source("s1")
                .expect("查询 pending");
            assert!(pending
                .iter()
                .all(|row| row.state == PendingState::AwaitingRetry));
        }
        // 频道上限触发截断：只探测第一批，剩余行回填重试。
        {
            let fixture = ProbeFixture::new(1);
            let rows = fixture.seed_pending(&[
                new_pending("k1", "http://up/1.m3u8", 0, GuardScope::Source),
                new_pending("k2", "http://up/2.m3u8", 0, GuardScope::Source),
            ]);
            let items = fixture.work_items(&rows);
            let task = fixture.task();
            let mut budget = fixture.budget(&task);
            Arc::get_mut(&mut budget).expect("独占预算").max_channels = 1;
            let fake = Arc::new(FakeProber::new());
            let outcome = run_probe(&fixture, items, &task, budget, fake.clone()).await;
            assert_eq!(outcome.stop, StopReason::Truncated);
            assert_eq!(outcome.samples.len(), 1);
            assert_eq!(fake.calls.load(Ordering::SeqCst), 1);
            assert_eq!(outcome.remaining_pending_ids, vec![rows[1].id]);
            let pending = fixture
                .state
                .task_store
                .pending_for_source("s1")
                .expect("查询 pending");
            let first = pending
                .iter()
                .find(|row| row.planned_key == "k1")
                .expect("k1");
            let second = pending
                .iter()
                .find(|row| row.planned_key == "k2")
                .expect("k2");
            assert_eq!(first.state, PendingState::AwaitingProbe);
            assert_eq!(second.state, PendingState::AwaitingRetry);
        }
        // 字节预算耗尽同样截断。
        {
            let fixture = ProbeFixture::new(1);
            let rows = fixture.seed_pending(&[
                new_pending("k1", "http://up/1.m3u8", 0, GuardScope::Source),
                new_pending("k2", "http://up/2.m3u8", 0, GuardScope::Source),
            ]);
            let items = fixture.work_items(&rows);
            let task = fixture.task();
            let mut budget = TaskGroupBudget::from_config(
                &fixture.config,
                task.cancel.clone(),
                task.yield_requested.clone(),
            );
            budget.max_bytes = 512;
            let mut fake = FakeProber::new();
            fake.bytes = 4096;
            let fake = Arc::new(fake);
            let outcome = run_probe(&fixture, items, &task, Arc::new(budget), fake.clone()).await;
            assert_eq!(outcome.stop, StopReason::Truncated);
            assert_eq!(outcome.samples.len(), 1);
            assert_eq!(outcome.remaining_pending_ids, vec![rows[1].id]);
        }
        // 全部处理完：即使字节预算超出，停止原因仍为 Done。
        {
            let fixture = ProbeFixture::new(2);
            let rows = fixture.seed_pending(&[
                new_pending("k1", "http://up/1.m3u8", 0, GuardScope::Source),
                new_pending("k2", "http://up/2.m3u8", 0, GuardScope::Source),
            ]);
            let items = fixture.work_items(&rows);
            let task = fixture.task();
            let mut budget = TaskGroupBudget::from_config(
                &fixture.config,
                task.cancel.clone(),
                task.yield_requested.clone(),
            );
            budget.max_bytes = 512;
            let mut fake = FakeProber::new();
            fake.bytes = 4096;
            let fake = Arc::new(fake);
            let outcome = run_probe(&fixture, items, &task, Arc::new(budget), fake.clone()).await;
            assert_eq!(outcome.stop, StopReason::Done);
            assert_eq!(outcome.samples.len(), 2);
            assert!(outcome.remaining_pending_ids.is_empty());
        }
    }

    #[tokio::test]
    async fn shared_budget_child_cancel_and_yield_stay_isolated_from_siblings() {
        let fixture = ProbeFixture::new_with(1, |config| {
            config.quality.probe_cache_enabled = false;
        });
        let rows = fixture.seed_pending(&[
            new_pending("k1", "http://up/1.m3u8", 0, GuardScope::Source),
            new_pending("k2", "http://up/2.m3u8", 0, GuardScope::Source),
            new_pending("k3", "http://up/3.m3u8", 0, GuardScope::Source),
            new_pending("k4", "http://up/4.m3u8", 0, GuardScope::Source),
        ]);
        let items = fixture.work_items(&rows);
        let budget = Arc::new(TaskGroupBudget::from_config(
            &fixture.config,
            CancelFlag::new(),
            CancelFlag::new(),
        ));
        let fake = Arc::new(FakeProber::new());

        let cancelled_task = fixture.task();
        cancelled_task.cancel.cancel();
        let cancelled = run_probe(
            &fixture,
            vec![items[0].clone()],
            &cancelled_task,
            budget.clone(),
            fake.clone(),
        )
        .await;
        assert_eq!(cancelled.stop, StopReason::Cancelled);
        assert_eq!(cancelled.bytes, 0);
        assert_eq!(fake.calls.load(Ordering::SeqCst), 0);
        assert!(
            !budget.cancel.is_cancelled(),
            "子任务取消不得置位共享预算取消"
        );
        let sibling_after_cancel = fixture.task();
        let sibling = run_probe(
            &fixture,
            vec![items[1].clone()],
            &sibling_after_cancel,
            budget.clone(),
            fake.clone(),
        )
        .await;
        assert_eq!(sibling.stop, StopReason::Done);
        assert_eq!(sibling.samples.len(), 1);
        assert_eq!(
            fake.calls.load(Ordering::SeqCst),
            1,
            "兄弟任务不受其他子任务取消影响"
        );

        let yielded_task = fixture.task();
        yielded_task.yield_requested.cancel();
        let yielded = run_probe(
            &fixture,
            vec![items[2].clone()],
            &yielded_task,
            budget.clone(),
            fake.clone(),
        )
        .await;
        assert_eq!(yielded.stop, StopReason::Yielded);
        assert!(!budget.cancel.is_cancelled());
        assert!(
            !budget.yield_requested.is_cancelled(),
            "子任务让出不得置位共享预算让出"
        );
        assert_eq!(fake.calls.load(Ordering::SeqCst), 1);
        let sibling_after_yield = fixture.task();
        let sibling = run_probe(
            &fixture,
            vec![items[3].clone()],
            &sibling_after_yield,
            budget.clone(),
            fake.clone(),
        )
        .await;
        assert_eq!(sibling.stop, StopReason::Done);
        assert_eq!(sibling.samples.len(), 1);
        assert_eq!(
            fake.calls.load(Ordering::SeqCst),
            2,
            "兄弟任务不受其他子任务让出影响"
        );
    }

    #[tokio::test]
    async fn parent_cancel_stops_shared_budget_child() {
        let fixture = ProbeFixture::new_with(1, |config| {
            config.quality.probe_cache_enabled = false;
        });
        let rows =
            fixture.seed_pending(&[new_pending("k1", "http://up/1.m3u8", 0, GuardScope::Source)]);
        let items = fixture.work_items(&rows);
        let queue = fixture.state.quality_queue.clone();
        let run_id = "run-parent-cancel";
        queue.register_parent(
            periodic_parent(run_id, crate::quality::state::RunScope::All, fixture.now),
            Vec::new(),
            fixture.now,
        );
        let budget = queue
            .parent_budget(run_id, &fixture.config)
            .expect("父运行共享预算");
        assert!(!budget.cancel.is_cancelled());
        assert_eq!(
            queue.cancel_parent(Some(run_id), fixture.now),
            Some(vec![run_id.to_string()])
        );
        assert!(budget.cancel.is_cancelled(), "父运行取消必须作用于共享预算");
        let task = fixture.task();
        assert!(!task.cancel.is_cancelled(), "子任务自身未取消");
        let fake = Arc::new(FakeProber::new());
        let outcome = run_probe(&fixture, items, &task, budget, fake.clone()).await;
        assert_eq!(outcome.stop, StopReason::Cancelled);
        assert_eq!(outcome.bytes, 0);
        assert_eq!(
            fake.calls.load(Ordering::SeqCst),
            0,
            "父取消后子任务不得探测"
        );
    }

    fn pass_stored() -> StoredMeasurement {
        StoredMeasurement {
            reachable: true,
            probe_error: false,
            error: None,
            http_status: Some(200),
            delay_ms: Some(10),
            speed_mib: Some(5.0),
            width: None,
            height: None,
            bytes: 100,
            complete: true,
        }
    }

    struct ReuseResult {
        calls: usize,
        sample: SampleSummary,
        checked_at: i64,
        ledger_after: Option<LedgerRow>,
    }

    async fn probe_one_with_ledger(
        status: Option<LedgerStatus>,
        age_secs: i64,
        stored: Option<StoredMeasurement>,
        bypass_cache: bool,
    ) -> ReuseResult {
        let fixture = ProbeFixture::new(1);
        let rows =
            fixture.seed_pending(&[new_pending("k1", "http://up/1.m3u8", 0, GuardScope::Source)]);
        let items = fixture.work_items(&rows);
        let fingerprint = items[0].candidate_fingerprint.clone().expect("候选指纹");
        let checked_at = fixture.now - age_secs;
        if let Some(status) = status {
            let measurement = stored
                .as_ref()
                .map(|value| serde_json::to_string(value).expect("序列化测量"))
                .unwrap_or_else(|| "{}".into());
            fixture.put_ledger(&LedgerRow {
                source_id: "s1".into(),
                incarnation: "inc".into(),
                candidate_fingerprint: fingerprint.clone(),
                source_key: "k1".into(),
                url_hash: items[0].candidate.url_hash.clone(),
                rule_hash: String::new(),
                probe_fingerprint: String::new(),
                status,
                attempts: 0,
                checked_at,
                next_check_at: 0,
                measurement,
            });
        }
        let mut task = fixture.task();
        task.bypass_cache = bypass_cache;
        let budget = fixture.budget(&task);
        let fake = Arc::new(FakeProber::new());
        let outcome = run_probe(&fixture, items, &task, budget, fake.clone()).await;
        assert_eq!(outcome.samples.len(), 1);
        let ledger_after = fixture
            .state
            .task_store
            .ledger_get("s1", "inc", &fingerprint)
            .expect("查询账本");
        ReuseResult {
            calls: fake.calls.load(Ordering::SeqCst),
            sample: outcome.samples.into_iter().next().expect("样本"),
            checked_at,
            ledger_after,
        }
    }

    #[tokio::test]
    async fn probe_task_reuses_fresh_ledger_without_probe() {
        let interval = 6 * 3_600;
        for status in [LedgerStatus::Admitted, LedgerStatus::Kept] {
            let result = probe_one_with_ledger(Some(status), 10, Some(pass_stored()), false).await;
            assert_eq!(result.calls, 0, "{status:?} 新鲜判定不得调用 Prober");
            assert_eq!(result.sample.class, SampleClass::LedgerVerdictReuse);
            assert_eq!(result.sample.outcome, SampleOutcome::Pass);
            assert_eq!(result.sample.measured_at, result.checked_at);
            assert_eq!(
                result.ledger_after.expect("账本").checked_at,
                result.checked_at,
                "账本复用不得重写测量行"
            );
        }
        let result =
            probe_one_with_ledger(Some(LedgerStatus::Measured), 10, Some(pass_stored()), false)
                .await;
        assert_eq!(result.calls, 0, "新鲜完整测量不得调用 Prober");
        assert_eq!(result.sample.class, SampleClass::LedgerMeasurementReuse);
        assert_eq!(result.sample.outcome, SampleOutcome::Pass);
        assert_eq!(result.sample.measured_at, result.checked_at);
        assert_eq!(
            result.ledger_after.expect("账本").status,
            LedgerStatus::Measured
        );

        // 失败类 verdict 不得复用。
        let result =
            probe_one_with_ledger(Some(LedgerStatus::Rejected), 10, Some(pass_stored()), false)
                .await;
        assert_eq!(result.calls, 1);
        assert_eq!(result.sample.class, SampleClass::RealProbe);

        // 过期判定不得复用。
        let result = probe_one_with_ledger(
            Some(LedgerStatus::Admitted),
            interval + 1,
            Some(pass_stored()),
            false,
        )
        .await;
        assert_eq!(result.calls, 1);
        assert_eq!(result.sample.class, SampleClass::RealProbe);

        // 不完整测量不得复用。
        let mut incomplete = pass_stored();
        incomplete.complete = false;
        let result =
            probe_one_with_ledger(Some(LedgerStatus::Measured), 10, Some(incomplete), false).await;
        assert_eq!(result.calls, 1);
        assert_eq!(result.sample.class, SampleClass::RealProbe);

        // 手动绕过缓存：两类复用都跳过。
        let result =
            probe_one_with_ledger(Some(LedgerStatus::Admitted), 10, Some(pass_stored()), true)
                .await;
        assert_eq!(result.calls, 1);
        assert_eq!(result.sample.class, SampleClass::RealProbe);
        let result =
            probe_one_with_ledger(Some(LedgerStatus::Measured), 10, Some(pass_stored()), true)
                .await;
        assert_eq!(result.calls, 1);
        assert_eq!(result.sample.class, SampleClass::RealProbe);
    }

    #[test]
    fn admission_work_uses_payload_when_lazy_and_replans_with_body() {
        let m3u = "#EXTM3U\n\
#EXTINF:-1 tvg-id=\"c1\" group-title=\"体育\",频道一\n\
#EXTVLCOPT:http-referer=https://example.test/ref\n\
http://up/live.m3u8\n";
        let mut config = Config::default();
        config.quality.enabled = true;
        config.quality.rules.min_speed_mib = 0.5;
        let source = PlaylistSource {
            id: "s1".into(),
            enabled: true,
            mode: "sync".into(),
            quality: Some(QualityOverride {
                min_speed_mib: Some(1.5),
                ..QualityOverride::default()
            }),
            ..PlaylistSource::default()
        };
        config.playlist.sources.push(source.clone());
        let entries = crate::m3u::parse_auto(m3u);
        let plan = crate::subscription::plan(&config, &source, &entries);
        assert_eq!(plan.channels.len(), 1);
        let planned = plan.channels[0].clone();
        let group = plan.groups[0].clone();
        let payload = PendingPayload {
            channel: planned.clone(),
            group: group.clone(),
        };
        let row = crate::quality::task_store::PendingRow {
            id: 7,
            source_id: "s1".into(),
            incarnation: "inc".into(),
            generation: 1,
            kind: PendingKind::New,
            existing_gid: String::new(),
            existing_cid: String::new(),
            existing_key: String::new(),
            existing_url_hash: String::new(),
            planned_key: planned.key.clone(),
            candidate_fingerprint: "pending-fp".into(),
            payload_version: PENDING_PAYLOAD_VERSION,
            payload: serde_json::to_string(&payload).expect("序列化载荷"),
            plan_hash: identity::plan_hash(&config, &source),
            state: PendingState::AwaitingProbe,
            attempts: 0,
            guard_scope: GuardScope::Source,
            next_due: 0,
            updated_at: 0,
        };

        // 无正文（lazy）：直接使用 pending 载荷。
        let AdmissionWork::Items(items) =
            build_admission_work(&config, &source, std::slice::from_ref(&row), None, false)
                .expect("惰性构造")
        else {
            panic!("lazy 应返回 Items");
        };
        assert_eq!(items.len(), 1);
        let item = &items[0];
        assert_eq!(item.class, WorkItemClass::PendingNew);
        assert_eq!(item.pending_id, Some(7));
        assert_eq!(item.candidate.key, planned.key);
        assert_eq!(item.candidate.source_key, planned.key);
        assert_eq!(item.candidate.url, planned.url);
        assert_eq!(
            item.candidate.headers,
            vec![(
                "Referer".to_string(),
                "https://example.test/ref".to_string()
            )]
        );
        assert_eq!(item.candidate.rules.min_speed_mib, 1.5);
        assert!(item.candidate.rules.enabled);
        assert_eq!(item.candidate.existing_url, None);
        assert_eq!(item.candidate.gid, "");
        assert_eq!(item.identity_key, planned.key);
        assert!(item
            .candidate_fingerprint
            .as_deref()
            .is_some_and(|fingerprint| !fingerprint.is_empty()));
        assert_eq!(item.payload.as_ref(), Some(&payload));

        // 有正文且与 pending 一致：按正文重新规划。
        let AdmissionWork::Items(replanned) = build_admission_work(
            &config,
            &source,
            std::slice::from_ref(&row),
            Some(m3u),
            false,
        )
        .expect("重新规划") else {
            panic!("匹配正文应返回 Items");
        };
        assert_eq!(replanned.len(), 1);
        assert_eq!(replanned[0].candidate.url, planned.url);
        assert_eq!(replanned[0].candidate.headers, item.candidate.headers);
        assert_eq!(
            replanned[0].candidate_fingerprint,
            item.candidate_fingerprint
        );

        // 正文与 pending 不匹配：同 tvg-id 但 URL 变了，必须重新同步。
        let changed = m3u.replace("http://up/live.m3u8", "http://up/other.m3u8");
        let work = build_admission_work(
            &config,
            &source,
            std::slice::from_ref(&row),
            Some(&changed),
            false,
        )
        .expect("重新规划");
        assert!(matches!(work, AdmissionWork::NeedsResync));

        // 计划哈希不一致。
        let mut bad_hash = row.clone();
        bad_hash.plan_hash = "other-plan".into();
        let work = build_admission_work(&config, &source, &[bad_hash], Some(m3u), false)
            .expect("重新规划");
        assert!(matches!(work, AdmissionWork::NeedsResync));

        // 不支持的载荷版本。
        let mut old_payload = row.clone();
        old_payload.payload_version = 0;
        let work =
            build_admission_work(&config, &source, &[old_payload], None, false).expect("构造");
        assert!(matches!(work, AdmissionWork::NeedsResync));
    }

    #[test]
    fn admission_work_builds_url_change_with_existing_channel_identity() {
        let m3u = "#EXTM3U\n\
#EXTINF:-1 tvg-id=\"c1\" group-title=\"体育\",频道一\n\
http://up/new.m3u8\n";
        let mut config = Config::default();
        config.quality.enabled = true;
        let source = PlaylistSource {
            id: "s1".into(),
            enabled: true,
            mode: "sync".into(),
            ..PlaylistSource::default()
        };
        config.playlist.sources.push(source.clone());
        config.groups.push(Group {
            id: "g1".into(),
            name: "体育".into(),
            origin: "sync".into(),
            source_id: "s1".into(),
            source_group: "体育".into(),
            channels: vec![Channel {
                id: "c1".into(),
                name: "频道一".into(),
                url: "http://up/old.m3u8".into(),
                source_id: "s1".into(),
                source_key: "id:c1".into(),
                sync_follow: true,
                ..Channel::default()
            }],
            ..Group::default()
        });
        let entries = crate::m3u::parse_auto(m3u);
        let plan = crate::subscription::plan(&config, &source, &entries);
        assert_eq!(plan.channels.len(), 1);
        let payload = PendingPayload {
            channel: plan.channels[0].clone(),
            group: plan.groups[0].clone(),
        };
        let old_url_hash = url_hash_hex("http://up/old.m3u8");
        let row = crate::quality::task_store::PendingRow {
            id: 9,
            source_id: "s1".into(),
            incarnation: "inc".into(),
            generation: 1,
            kind: PendingKind::UrlChange,
            existing_gid: "g1".into(),
            existing_cid: "c1".into(),
            existing_key: "id:c1".into(),
            existing_url_hash: old_url_hash.clone(),
            planned_key: plan.channels[0].key.clone(),
            candidate_fingerprint: "pending-fp".into(),
            payload_version: PENDING_PAYLOAD_VERSION,
            payload: serde_json::to_string(&payload).expect("序列化载荷"),
            plan_hash: identity::plan_hash(&config, &source),
            state: PendingState::AwaitingProbe,
            attempts: 0,
            guard_scope: GuardScope::Source,
            next_due: 0,
            updated_at: 0,
        };
        let AdmissionWork::Items(items) =
            build_admission_work(&config, &source, std::slice::from_ref(&row), None, false)
                .expect("lazy 构造")
        else {
            panic!("lazy 应返回 Items");
        };
        assert_eq!(items.len(), 1);
        let item = &items[0];
        assert_eq!(item.class, WorkItemClass::PendingUrlChange);
        assert_eq!(item.candidate.gid, "g1");
        assert_eq!(item.candidate.cid, "c1");
        assert_eq!(
            item.candidate.existing_url.as_deref(),
            Some("http://up/old.m3u8")
        );
        assert!(item.candidate.is_url_change);
        assert_eq!(item.identity_key, "id:c1");
        assert_eq!(item.candidate.key, plan.channels[0].key);
        assert_eq!(item.candidate.url, "http://up/new.m3u8");

        let AdmissionWork::Items(replanned) =
            build_admission_work(&config, &source, &[row], Some(m3u), false).expect("重新规划")
        else {
            panic!("正文一致应返回 Items");
        };
        assert_eq!(replanned.len(), 1);
        assert_eq!(
            replanned[0].candidate.existing_url,
            item.candidate.existing_url
        );
    }

    #[tokio::test]
    async fn after_finish_done_commits_parent_and_marks_done() {
        let fixture = ProbeFixture::new(1);
        fixture
            .state
            .mutate_admission(&[], |config| {
                config.groups.push(crate::config::model::Group {
                    id: "g1".into(),
                    name: "手动组".into(),
                    offline_on_fail: true,
                    channels: vec![crate::config::model::Channel {
                        id: "c1".into(),
                        name: "频道1".into(),
                        url: "http://up/c1.m3u8".into(),
                        ..crate::config::model::Channel::default()
                    }],
                    ..crate::config::model::Group::default()
                });
                Ok(Vec::new())
            })
            .await
            .expect("添加手动频道");
        let queue = fixture.state.quality_queue.clone();
        let run_id = format!("run-{}", uuid::Uuid::new_v4());
        let slot = SlotKey::ManualChannel {
            gid: "g1".into(),
            cid: "c1".into(),
        };
        queue.register_parent(
            crate::quality::queue::ParentRun {
                run_id: run_id.clone(),
                trigger: crate::quality::engine::RunTrigger::Schedule,
                scope: crate::quality::state::RunScope::All,
                kind: crate::quality::queue::ParentKind::Periodic,
                state: ParentState::Queued,
                cancel: CancelFlag::new(),
                created_at: fixture.now,
                started_at: None,
                finished_at: None,
                children: std::collections::BTreeMap::new(),
                stats: TaskStats::default(),
                bypass_cache: false,
                include_not_due: false,
                measure_only: false,
            },
            vec![slot.clone()],
            fixture.now,
        );
        let dispatched = queue.try_dispatch(fixture.now).expect("检测任务");
        let measurement = StoredMeasurement {
            reachable: true,
            probe_error: false,
            error: None,
            http_status: Some(200),
            delay_ms: Some(10),
            speed_mib: Some(5.0),
            width: None,
            height: None,
            bytes: 0,
            complete: true,
        };
        let sample = SampleSummary {
            slot,
            source_id: String::new(),
            incarnation: String::new(),
            generation: 0,
            pending_id: None,
            candidate_fingerprint: None,
            gid: "g1".into(),
            cid: "c1".into(),
            source_key: String::new(),
            url_hash: crate::quality::admission::url_hash_hex("http://up/c1.m3u8"),
            upstream_fingerprint: crate::quality::manual::upstream_fingerprint_for(
                fixture.state.snapshot().as_ref(),
                "g1",
                "c1",
            )
            .unwrap_or_default(),
            identity_key: String::new(),
            guard_scope: GuardScope::Source,
            outcome: SampleOutcome::Pass,
            class: SampleClass::ManualChannel,
            measured_at: fixture.now - 2,
            attempts: 0,
            probe_group: "manual".into(),
            measurement: Some(measurement),
            invalid: false,
            note: None,
        };
        let report = TaskReport {
            task_id: dispatched.task.task_id.clone(),
            generation: dispatched.task.generation,
            disposition: TaskDisposition::Done,
            stats: TaskStats::default(),
            samples: vec![sample],
            note: None,
        };
        let outcome = queue.finish(
            &dispatched.task.task_id,
            dispatched.task.generation,
            report,
            fixture.now,
        );
        assert_eq!(outcome.parent_ready.as_deref(), Some(run_id.as_str()));
        let runner = RealTaskRunner {
            state: Arc::downgrade(&fixture.state),
        };
        runner.after_finish(&outcome, &queue).await;
        assert_eq!(
            queue
                .parent_snapshot(&run_id, fixture.now)
                .expect("父运行")
                .state,
            ParentState::Done
        );
        let result = fixture
            .state
            .quality_store
            .get("channel:g1/c1")
            .expect("查询结果")
            .expect("手动结果");
        assert_eq!(result.action, "kept");
        assert!(fixture.state.quality.get("g1", "c1").is_some());
    }

    #[tokio::test]
    async fn after_finish_commit_error_marks_parent_failed() {
        let fixture = ProbeFixture::new(1);
        let plan_hash = identity::plan_hash(&fixture.config, &fixture.source);
        let state_row = crate::quality::task_store::SourceState {
            source_id: "s1".into(),
            incarnation: "inc".into(),
            generation: 1,
            plan_hash: plan_hash.clone(),
            resync_due: 0,
            recovery_attempts: 0,
            recovery_next_due: 0,
            updated_at: fixture.now,
        };
        let row = crate::quality::task_store::NewPending {
            source_id: "s1".into(),
            incarnation: "inc".into(),
            generation: 1,
            kind: PendingKind::New,
            existing_gid: String::new(),
            existing_cid: String::new(),
            existing_key: String::new(),
            existing_url_hash: String::new(),
            planned_key: "k1".into(),
            candidate_fingerprint: "fp".into(),
            payload_version: PENDING_PAYLOAD_VERSION,
            payload: "not-json".into(),
            plan_hash,
            state: PendingState::AwaitingProbe,
            attempts: 0,
            guard_scope: GuardScope::Source,
            next_due: 0,
        };
        {
            let mut conn = fixture
                .state
                .conn
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            let tx = conn.transaction().expect("事务");
            TaskStore::put_source_state_tx(&tx, &state_row).expect("源状态");
            TaskStore::replace_source_pending_tx(&tx, "s1", &[row]).expect("pending");
            tx.commit().expect("提交");
        }
        let pending_id = fixture
            .state
            .task_store
            .pending_for_source("s1")
            .expect("查询 pending")[0]
            .id;
        let queue = fixture.state.quality_queue.clone();
        let run_id = format!("run-{}", uuid::Uuid::new_v4());
        let slot = SlotKey::Source("s1".into());
        queue.register_parent(
            crate::quality::queue::ParentRun {
                run_id: run_id.clone(),
                trigger: crate::quality::engine::RunTrigger::Schedule,
                scope: crate::quality::state::RunScope::All,
                kind: crate::quality::queue::ParentKind::Periodic,
                state: ParentState::Queued,
                cancel: CancelFlag::new(),
                created_at: fixture.now,
                started_at: None,
                finished_at: None,
                children: std::collections::BTreeMap::new(),
                stats: TaskStats::default(),
                bypass_cache: false,
                include_not_due: false,
                measure_only: false,
            },
            vec![slot.clone()],
            fixture.now,
        );
        let dispatched = queue.try_dispatch(fixture.now).expect("检测任务");
        let sample = SampleSummary {
            slot,
            source_id: "s1".into(),
            incarnation: "inc".into(),
            generation: 1,
            pending_id: Some(pending_id),
            candidate_fingerprint: Some("fp".into()),
            gid: String::new(),
            cid: String::new(),
            source_key: "k1".into(),
            url_hash: String::new(),
            upstream_fingerprint: String::new(),
            identity_key: "k1".into(),
            guard_scope: GuardScope::Source,
            outcome: SampleOutcome::Pass,
            class: SampleClass::RealProbe,
            measured_at: fixture.now - 2,
            attempts: 0,
            probe_group: "probe".into(),
            measurement: None,
            invalid: false,
            note: None,
        };
        let report = TaskReport {
            task_id: dispatched.task.task_id.clone(),
            generation: dispatched.task.generation,
            disposition: TaskDisposition::Done,
            stats: TaskStats::default(),
            samples: vec![sample],
            note: None,
        };
        let outcome = queue.finish(
            &dispatched.task.task_id,
            dispatched.task.generation,
            report,
            fixture.now,
        );
        assert_eq!(outcome.parent_ready.as_deref(), Some(run_id.as_str()));
        let runner = RealTaskRunner {
            state: Arc::downgrade(&fixture.state),
        };
        runner.after_finish(&outcome, &queue).await;
        assert_eq!(
            queue
                .parent_snapshot(&run_id, fixture.now)
                .expect("父运行")
                .state,
            ParentState::Failed
        );
        assert!(fixture
            .state
            .snapshot()
            .groups
            .iter()
            .flat_map(|group| group.channels.iter())
            .all(|channel| channel.source_key != "k1"));
        assert_eq!(
            fixture
                .state
                .task_store
                .pending_for_source("s1")
                .expect("查询 pending")
                .len(),
            1
        );
    }

    struct DetectFixture {
        state: Arc<AppState>,
        dir: std::path::PathBuf,
        now: i64,
    }

    impl DetectFixture {
        fn new(config: Config) -> Self {
            let dir =
                std::env::temp_dir().join(format!("tvb-detect-worker-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&dir).expect("建临时目录");
            let mut config = config;
            config.cache.disk_path = dir.join("cache").to_string_lossy().into_owned();
            let state = Arc::new(
                AppState::new(
                    dir.join("tvb.db"),
                    config,
                    Arc::new(crate::logging::RingBuffer::default()),
                )
                .expect("创建测试状态"),
            );
            let now = crate::schedule::now_epoch();
            Self { state, dir, now }
        }

        fn tx<T>(
            &self,
            run: impl FnOnce(&rusqlite::Transaction<'_>) -> anyhow::Result<T>,
        ) -> anyhow::Result<T> {
            let mut conn = self
                .state
                .conn
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            let tx = conn.transaction()?;
            let value = run(&tx)?;
            tx.commit()?;
            Ok(value)
        }

        fn seed_source_state(
            &self,
            source_id: &str,
            incarnation: &str,
            generation: u64,
        ) -> crate::quality::task_store::SourceState {
            let config = self.state.snapshot();
            let source = config
                .playlist
                .sources
                .iter()
                .find(|source| source.id == source_id)
                .expect("测试源存在");
            let row = crate::quality::task_store::SourceState {
                source_id: source_id.to_string(),
                incarnation: incarnation.to_string(),
                generation,
                plan_hash: identity::plan_hash(&config, source),
                resync_due: 0,
                recovery_attempts: 0,
                recovery_next_due: 0,
                updated_at: self.now,
            };
            let clone = row.clone();
            self.tx(|tx| TaskStore::put_source_state_tx(tx, &clone))
                .expect("写入源状态");
            row
        }

        fn seed_pending(&self, source_id: &str, rows: &[NewPending]) {
            let mut conn = self
                .state
                .conn
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            let tx = conn.transaction().expect("事务");
            TaskStore::replace_source_pending_tx(&tx, source_id, rows).expect("写入 pending");
            tx.commit().expect("提交");
        }

        fn put_result(&self, result: &crate::quality::store::QualityResult) {
            let result = result.clone();
            self.tx(|tx| self.state.quality_store.upsert_many_tx(tx, &[result]))
                .expect("写入结果");
        }

        fn result(&self, key: &str) -> Option<crate::quality::store::QualityResult> {
            self.state.quality_store.get(key).expect("查询结果")
        }

        fn meta(&self, key: &str) -> Option<String> {
            self.state.quality_store.meta_get(key).expect("查询元数据")
        }
    }

    impl Drop for DetectFixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn detect_config() -> Config {
        let mut config = Config::default();
        config.quality.enabled = true;
        config.quality.queue_enabled = true;
        config.quality.probe_mode = "reachability".into();
        config.quality.schedule = "interval".into();
        config.quality.interval_hours = 6;
        config.playlist.sources.push(PlaylistSource {
            id: "s1".into(),
            enabled: true,
            mode: "sync".into(),
            ..PlaylistSource::default()
        });
        config
    }

    fn detect_group(gid: &str, source_id: &str, cid: &str, key: &str, url: &str) -> Group {
        Group {
            id: gid.into(),
            name: gid.into(),
            origin: "sync".into(),
            source_id: source_id.into(),
            source_group: gid.into(),
            channels: vec![Channel {
                id: cid.into(),
                name: cid.into(),
                url: url.into(),
                source_id: source_id.into(),
                source_key: key.into(),
                sync_follow: true,
                ..Channel::default()
            }],
            ..Group::default()
        }
    }

    fn periodic_parent(
        run_id: &str,
        scope: crate::quality::state::RunScope,
        now: i64,
    ) -> crate::quality::queue::ParentRun {
        crate::quality::queue::ParentRun {
            run_id: run_id.to_string(),
            trigger: crate::quality::engine::RunTrigger::Schedule,
            scope,
            kind: crate::quality::queue::ParentKind::Periodic,
            state: ParentState::Queued,
            cancel: CancelFlag::new(),
            created_at: now,
            started_at: None,
            finished_at: None,
            children: std::collections::BTreeMap::new(),
            stats: TaskStats::default(),
            bypass_cache: false,
            include_not_due: false,
            measure_only: false,
        }
    }

    fn detect_pending(source_id: &str, key: &str, url: &str, plan_hash: String) -> NewPending {
        let payload = PendingPayload {
            channel: PlannedChannel {
                key: key.into(),
                id_base: key.into(),
                name: format!("频道{key}"),
                source_name: format!("频道{key}"),
                rule_key: key.into(),
                output_hidden: false,
                match_rule: String::new(),
                url: url.into(),
                source_group: "体育".into(),
                target: "group:体育".into(),
                tvg_id: None,
                tvg_name: None,
                tvg_logo: None,
                headers: Vec::new(),
                dash: false,
            },
            group: PlannedGroup {
                original: "体育".into(),
                target: "group:体育".into(),
                name: "体育".into(),
                merge_id: String::new(),
                count: 1,
                quality: None,
            },
        };
        NewPending {
            source_id: source_id.into(),
            incarnation: "inc".into(),
            generation: 1,
            kind: PendingKind::New,
            existing_gid: String::new(),
            existing_cid: String::new(),
            existing_key: String::new(),
            existing_url_hash: String::new(),
            planned_key: key.into(),
            candidate_fingerprint: format!("pending-{key}"),
            payload_version: PENDING_PAYLOAD_VERSION,
            payload: serde_json::to_string(&payload).expect("序列化载荷"),
            plan_hash,
            state: PendingState::AwaitingProbe,
            attempts: 0,
            guard_scope: GuardScope::Source,
            next_due: 0,
        }
    }

    fn two_source_detect_config() -> Config {
        let mut config = detect_config();
        config.playlist.sources.push(PlaylistSource {
            id: "s2".into(),
            enabled: true,
            mode: "sync".into(),
            ..PlaylistSource::default()
        });
        config
    }

    fn seed_two_source_detect(fixture: &DetectFixture) {
        fixture.seed_source_state("s1", "inc", 1);
        fixture.seed_source_state("s2", "inc", 1);
        let config = fixture.state.snapshot();
        let plan_hash = |source_id: &str| {
            let source = config
                .playlist
                .sources
                .iter()
                .find(|source| source.id == source_id)
                .expect("测试源");
            identity::plan_hash(&config, source)
        };
        fixture.seed_pending(
            "s1",
            &[detect_pending(
                "s1",
                "k1",
                "http://up/k1.m3u8",
                plan_hash("s1"),
            )],
        );
        fixture.seed_pending(
            "s2",
            &[detect_pending(
                "s2",
                "k2",
                "http://up/k2.m3u8",
                plan_hash("s2"),
            )],
        );
    }

    fn two_source_slots() -> Vec<SlotKey> {
        vec![SlotKey::Source("s1".into()), SlotKey::Source("s2".into())]
    }

    async fn run_parent_children(
        fixture: &DetectFixture,
        parent: crate::quality::queue::ParentRun,
        slots: Vec<SlotKey>,
    ) -> (String, crate::quality::queue::ParentSnapshot) {
        let queue = fixture.state.quality_queue.clone();
        let run_id = parent.run_id.clone();
        queue.register_parent(parent, slots, fixture.now);
        let mut ready = false;
        for _ in 0..8 {
            let Some(dispatched) = queue.try_dispatch(fixture.now) else {
                break;
            };
            let report = execute_task(&fixture.state, dispatched).await;
            let task_id = report.task_id.clone();
            let generation = report.generation;
            let outcome = queue.finish(&task_id, generation, report, fixture.now);
            let runner = RealTaskRunner {
                state: Arc::downgrade(&fixture.state),
            };
            runner.after_finish(&outcome, &queue).await;
            if let Some(parent_id) = outcome.parent_ready.as_deref() {
                assert_eq!(parent_id, run_id);
                ready = true;
                break;
            }
        }
        assert!(ready, "父运行应在子任务完成后就绪");
        let snapshot = queue
            .parent_snapshot(&run_id, fixture.now)
            .expect("父运行快照");
        (run_id, snapshot)
    }

    fn install_prober(fixture: &DetectFixture, prober: Arc<dyn Prober>) {
        fixture.state.prober.store(Arc::new(prober));
    }

    struct UnreachableProber;

    #[async_trait::async_trait]
    impl Prober for UnreachableProber {
        async fn probe(&self, _state: &Arc<AppState>, request: ProbeRequest) -> CandidateOutcome {
            CandidateOutcome {
                candidate: request.candidate,
                measurement: Measurement {
                    reachable: false,
                    probe_error: false,
                    http_status: None,
                    delay_ms: None,
                    speed_mib: None,
                    width: None,
                    height: None,
                    error: Some("连接失败".into()),
                },
                verdict: Verdict {
                    ok: false,
                    reachable: false,
                    reason: Reason::Unreachable,
                },
                bytes: 0,
                duration_ms: 1,
                ffprobe_skipped: false,
            }
        }
    }

    #[tokio::test]
    async fn stale_source_two_source_parent_retries_and_commits_both_sources() {
        let fixture = DetectFixture::new(two_source_detect_config());
        seed_two_source_detect(&fixture);
        install_prober(&fixture, Arc::new(FakeProber::new()));
        let queue = fixture.state.quality_queue.clone();
        let run_id = format!("run-stale-{}", uuid::Uuid::new_v4());
        queue.register_parent(
            periodic_parent(&run_id, crate::quality::state::RunScope::All, fixture.now),
            two_source_slots(),
            fixture.now,
        );
        let mut ready = None;
        for _ in 0..2 {
            let dispatched = queue.try_dispatch(fixture.now).expect("检测任务");
            assert_eq!(dispatched.task.kind, TaskKind::Detect);
            let report = execute_task(&fixture.state, dispatched).await;
            assert!(report.samples.iter().all(|sample| sample.generation == 1));
            let task_id = report.task_id.clone();
            let generation = report.generation;
            let finished = queue.finish(&task_id, generation, report, fixture.now);
            if finished.parent_ready.is_some() {
                ready = Some(finished);
                break;
            }
        }
        let outcome = ready.expect("父运行就绪");
        assert_eq!(outcome.parent_ready.as_deref(), Some(run_id.as_str()));
        fixture
            .tx(|tx| {
                tx.execute(
                    "UPDATE quality_source_state SET generation = 2 WHERE source_id = 's2'",
                    [],
                )?;
                tx.execute(
                    "UPDATE quality_pending SET generation = 2, next_due = ?1, state = 'awaiting_probe' WHERE source_id = 's2'",
                    rusqlite::params![fixture.now + 180],
                )?;
                Ok(())
            })
            .expect("模拟检测期间同步更新 s2");
        let runner = RealTaskRunner {
            state: Arc::downgrade(&fixture.state),
        };
        runner.after_finish(&outcome, &queue).await;
        let snapshot = queue.parent_snapshot(&run_id, fixture.now).expect("父运行");
        assert_eq!(snapshot.state, ParentState::Active);
        assert_eq!(fixture.meta("last_run_at"), None);
        let s2 = snapshot
            .children
            .iter()
            .find(|child| child.slot == SlotKey::Source("s2".into()))
            .expect("s2 子任务");
        assert_eq!(s2.state, crate::quality::queue::ChildTaskState::Pending);
        assert_eq!(s2.retries, 1);
        assert_eq!(snapshot.stats.tested, 1, "重跑源旧统计必须扣除");
        assert_eq!(snapshot.stats.real_probes, 1, "重跑源旧统计必须扣除");
        assert!(fixture.result("sync:s1:k1").is_none());
        assert!(fixture.result("sync:s2:k2").is_none());
        let pending_s2 = fixture
            .state
            .task_store
            .pending_for_source("s2")
            .expect("查询 s2 pending");
        assert_eq!(pending_s2.len(), 1);
        assert!(
            pending_s2[0].next_due <= fixture.now,
            "重跑前必须释放 pending 到期时间"
        );

        let dispatched = queue.try_dispatch(fixture.now).expect("重跑 s2 检测");
        assert_eq!(dispatched.task.slot, SlotKey::Source("s2".into()));
        let report = execute_task(&fixture.state, dispatched).await;
        assert!(
            report.samples.iter().all(|sample| sample.generation == 2),
            "重跑必须读取新版本"
        );
        let task_id = report.task_id.clone();
        let generation = report.generation;
        let finished = queue.finish(&task_id, generation, report, fixture.now);
        assert_eq!(finished.parent_ready.as_deref(), Some(run_id.as_str()));
        runner.after_finish(&finished, &queue).await;
        assert_eq!(
            queue
                .parent_snapshot(&run_id, fixture.now)
                .expect("父运行")
                .state,
            ParentState::Done
        );
        assert!(fixture.result("sync:s1:k1").is_some());
        assert!(fixture.result("sync:s2:k2").is_some());
        assert!(fixture.meta("last_run_at").is_some());
    }

    #[tokio::test]
    async fn single_source_detect_parent_commits_once_and_marks_done() {
        let mut config = detect_config();
        config
            .groups
            .push(detect_group("g1", "s1", "c1", "k1", "http://up/c1.m3u8"));
        let fixture = DetectFixture::new(config);
        fixture.seed_source_state("s1", "inc", 1);
        let fake = Arc::new(FakeProber::new());
        install_prober(&fixture, fake.clone());
        let run_id = format!("run-{}", uuid::Uuid::new_v4());
        let slot = SlotKey::Source("s1".into());
        let (run_id, snapshot) = run_parent_children(
            &fixture,
            periodic_parent(
                &run_id,
                crate::quality::state::RunScope::Source("s1".into()),
                fixture.now,
            ),
            vec![slot],
        )
        .await;
        assert_eq!(snapshot.state, ParentState::Done);
        assert_eq!(snapshot.stats.admitted, 1, "单个子任务只提交一次");
        assert_eq!(snapshot.stats.bytes, 1024, "真实探测字节进入父运行统计");
        assert_eq!(fake.calls.load(Ordering::SeqCst), 1);
        let result = fixture.result("sync:s1:k1").expect("物化频道结果");
        assert_eq!(result.action, "admitted");
        assert_eq!(result.scope, "sync");
        let summary: serde_json::Value = serde_json::from_str(
            &fixture
                .meta("last_run_summary")
                .expect("周期写入 last_run_summary"),
        )
        .expect("解析运行摘要");
        assert_eq!(summary["bytes"], 1024, "运行摘要包含真实探测字节");
        let last_run = fixture
            .meta("last_run_at")
            .expect("周期写入 last_run_at")
            .parse::<i64>()
            .expect("时间戳");
        assert!(last_run >= fixture.now);
        let config = fixture.state.snapshot();
        let next = crate::quality::schedule::next_run_at(&config, last_run, last_run)
            .expect("下一次运行时间");
        assert_eq!(
            fixture.meta("next_run_at").as_deref(),
            Some(next.to_string().as_str())
        );
        assert_eq!(
            fixture.meta("last_run_id").as_deref(),
            Some(run_id.as_str())
        );
        assert_eq!(
            fixture
                .state
                .sources
                .statuses()
                .get("s1")
                .map(|status| status.gate_phase.as_str()),
            Some("done"),
            "源任务结束后无 pending 且无排队任务时写 done"
        );
    }

    #[tokio::test]
    async fn new_pending_detect_parent_marks_done_gate_phase_after_commit() {
        let config = detect_config();
        let fixture = DetectFixture::new(config);
        let state_row = fixture.seed_source_state("s1", "inc", 1);
        fixture.seed_pending(
            "s1",
            &[detect_pending(
                "s1",
                "k1",
                "http://up/k1.m3u8",
                state_row.plan_hash.clone(),
            )],
        );
        let fake = Arc::new(FakeProber::new());
        install_prober(&fixture, fake.clone());
        let run_id = format!("run-{}", uuid::Uuid::new_v4());
        let (_, snapshot) = run_parent_children(
            &fixture,
            periodic_parent(
                &run_id,
                crate::quality::state::RunScope::Source("s1".into()),
                fixture.now,
            ),
            vec![SlotKey::Source("s1".into())],
        )
        .await;
        assert_eq!(snapshot.state, ParentState::Done);
        assert_eq!(fake.calls.load(Ordering::SeqCst), 1);
        assert!(
            fixture
                .state
                .task_store
                .pending_for_source("s1")
                .expect("查询 pending")
                .is_empty(),
            "父提交删除已处理 pending"
        );
        assert_eq!(
            fixture
                .state
                .sources
                .statuses()
                .get("s1")
                .map(|status| status.gate_phase.as_str()),
            Some("done"),
            "父提交删除 pending 后门控应写 done 而非残留 queued"
        );
    }

    #[tokio::test]
    async fn detect_parent_commit_refreshes_all_source_gate_phases() {
        let mut config = two_source_detect_config();
        config.quality.max_channels_per_run = 1;
        let fixture = DetectFixture::new(config);
        seed_two_source_detect(&fixture);
        let fake = Arc::new(FakeProber::new());
        install_prober(&fixture, fake.clone());
        let run_id = format!("run-{}", uuid::Uuid::new_v4());
        let (_, snapshot) = run_parent_children(
            &fixture,
            periodic_parent(&run_id, crate::quality::state::RunScope::All, fixture.now),
            two_source_slots(),
        )
        .await;
        assert_eq!(snapshot.state, ParentState::Done);
        let statuses = fixture.state.sources.statuses();
        assert_eq!(
            statuses.get("s1").map(|status| status.gate_phase.as_str()),
            Some("done"),
            "已提交且无 pending 的源写 done"
        );
        assert_eq!(
            statuses.get("s2").map(|status| status.gate_phase.as_str()),
            Some("queued"),
            "仍有 pending 的源写 queued 而非残留 gating"
        );
    }

    #[tokio::test]
    async fn old_after_finish_skips_gate_when_slot_has_new_running_task() {
        let fixture = DetectFixture::new(detect_config());
        let queue = fixture.state.quality_queue.clone();
        let runner = RealTaskRunner {
            state: Arc::downgrade(&fixture.state),
        };
        let slot = SlotKey::Source("s1".into());
        let old_task = Task::admission_sync(slot.clone(), "s1", "inc", 1, None, false, fixture.now);
        let new_task = Task::admission_sync(slot.clone(), "s1", "inc", 1, None, false, fixture.now);
        queue.enqueue(old_task.clone(), fixture.now);
        let old_dispatched = queue.try_dispatch(fixture.now).expect("旧任务派发");
        queue.enqueue(new_task.clone(), fixture.now);
        let old_outcome = queue.finish(
            &old_dispatched.task.task_id,
            old_dispatched.task.generation,
            done_report(&old_dispatched.task),
            fixture.now,
        );
        assert!(old_outcome.applied);
        assert!(old_outcome.parent_ready.is_none());
        let new_dispatched = queue.try_dispatch(fixture.now).expect("新任务派发");
        assert_eq!(new_dispatched.task.task_id, new_task.task_id);
        fixture
            .state
            .sources
            .set_gate_phase("s1", "gating", fixture.now);

        for disposition in [
            TaskDisposition::Done,
            TaskDisposition::Failed,
            TaskDisposition::Superseded,
        ] {
            let outcome = FinishOutcome {
                applied: true,
                slot: slot.clone(),
                parent_ready: None,
                disposition,
            };
            runner.after_finish(&outcome, &queue).await;
            assert_eq!(
                fixture
                    .state
                    .sources
                    .statuses()
                    .get("s1")
                    .map(|status| status.gate_phase.as_str()),
                Some("gating"),
                "旧任务 {disposition:?} 的 after_finish 不得覆盖新任务阶段"
            );
        }
        assert_eq!(queue.snapshot(fixture.now).running, 1);
        assert!(
            queue
                .finish(
                    &new_dispatched.task.task_id,
                    new_dispatched.task.generation,
                    done_report(&new_dispatched.task),
                    fixture.now,
                )
                .applied
        );
    }

    #[tokio::test]
    async fn cancel_race_during_parent_commit_skips_gate_refresh() {
        let fixture = DetectFixture::new(detect_config());
        let queue = fixture.state.quality_queue.clone();
        let slot = SlotKey::Source("s1".into());
        let run_id = format!("run-{}", uuid::Uuid::new_v4());
        queue.register_parent(
            periodic_parent(
                &run_id,
                crate::quality::state::RunScope::Source("s1".into()),
                fixture.now,
            ),
            vec![slot.clone()],
            fixture.now,
        );
        let dispatched = queue.try_dispatch(fixture.now).expect("检测子任务派发");
        fixture
            .state
            .sources
            .set_gate_phase("s1", "gating", fixture.now);
        let outcome = queue.finish(
            &dispatched.task.task_id,
            dispatched.task.generation,
            done_report(&dispatched.task),
            fixture.now,
        );
        assert!(outcome.applied);
        assert_eq!(outcome.parent_ready.as_deref(), Some(run_id.as_str()));

        let guard = fixture.state.admission_lock.clone().lock_owned().await;
        let runner = RealTaskRunner {
            state: Arc::downgrade(&fixture.state),
        };
        let queue_clone = queue.clone();
        let handle = tokio::spawn(async move {
            runner.after_finish(&outcome, &queue_clone).await;
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(queue.cancel_parent(Some(&run_id), fixture.now).is_some());
        drop(guard);
        handle.await.expect("after_finish 任务完成");
        assert_eq!(
            fixture
                .state
                .sources
                .statuses()
                .get("s1")
                .map(|status| status.gate_phase.as_str()),
            Some("gating"),
            "finish_parent 拒绝后不得用提交 Failed 覆盖门控"
        );
    }

    #[tokio::test]
    async fn rejected_finish_does_not_overwrite_source_gate_phase() {
        let fixture = DetectFixture::new(detect_config());
        fixture
            .state
            .sources
            .set_gate_phase("s1", "paused", fixture.now);
        let queue = fixture.state.quality_queue.clone();
        let slot = SlotKey::Source("s1".into());
        let task = Task::admission_sync(slot.clone(), "s1", "inc", 1, None, false, fixture.now);
        queue.enqueue(task, fixture.now);
        let dispatched = queue.try_dispatch(fixture.now).expect("派发准入同步");
        let report = TaskReport {
            task_id: dispatched.task.task_id.clone(),
            generation: dispatched.task.generation,
            disposition: TaskDisposition::Done,
            stats: TaskStats::default(),
            samples: Vec::new(),
            note: None,
        };
        let outcome = queue.finish(
            &dispatched.task.task_id,
            dispatched.task.generation + 1,
            report,
            fixture.now,
        );
        assert!(!outcome.applied);
        let runner = RealTaskRunner {
            state: Arc::downgrade(&fixture.state),
        };
        runner.after_finish(&outcome, &queue).await;
        assert_eq!(
            fixture
                .state
                .sources
                .statuses()
                .get("s1")
                .map(|status| status.gate_phase.as_str()),
            Some("paused"),
            "applied=false 不得覆盖已有门控阶段"
        );
    }

    #[tokio::test]
    async fn detect_parent_shares_max_channels_across_children() {
        let mut config = two_source_detect_config();
        config.quality.max_channels_per_run = 1;
        let fixture = DetectFixture::new(config);
        seed_two_source_detect(&fixture);
        let fake = Arc::new(FakeProber::new());
        install_prober(&fixture, fake.clone());
        let run_id = format!("run-{}", uuid::Uuid::new_v4());
        let (_, snapshot) = run_parent_children(
            &fixture,
            periodic_parent(&run_id, crate::quality::state::RunScope::All, fixture.now),
            two_source_slots(),
        )
        .await;
        assert_eq!(snapshot.state, ParentState::Done);
        assert_eq!(
            fake.calls.load(Ordering::SeqCst),
            1,
            "共享频道上限 1 时父运行全部子任务合计只探测一次"
        );
        let pending_s2 = fixture
            .state
            .task_store
            .pending_for_source("s2")
            .expect("查询 s2 pending");
        assert_eq!(pending_s2.len(), 1, "第二槽 pending 保留");
        assert_eq!(
            pending_s2[0].state,
            PendingState::AwaitingRetry,
            "第二槽剩余 pending 必须回填 AwaitingRetry"
        );
    }

    #[tokio::test]
    async fn detect_parent_shares_byte_budget_across_children() {
        let mut config = two_source_detect_config();
        config.quality.budget_mb_per_run = 1;
        let fixture = DetectFixture::new(config);
        seed_two_source_detect(&fixture);
        let mut fake = FakeProber::new();
        fake.bytes = 2 * 1024 * 1024;
        let fake = Arc::new(fake);
        install_prober(&fixture, fake.clone());
        let run_id = format!("run-{}", uuid::Uuid::new_v4());
        let (_, snapshot) = run_parent_children(
            &fixture,
            periodic_parent(&run_id, crate::quality::state::RunScope::All, fixture.now),
            two_source_slots(),
        )
        .await;
        assert_eq!(snapshot.state, ParentState::Done);
        assert_eq!(
            fake.calls.load(Ordering::SeqCst),
            1,
            "第一子任务耗尽共享字节预算后第二子任务不得再探测"
        );
        let pending_s2 = fixture
            .state
            .task_store
            .pending_for_source("s2")
            .expect("查询 s2 pending");
        assert_eq!(pending_s2.len(), 1);
        assert_eq!(
            pending_s2[0].state,
            PendingState::AwaitingRetry,
            "共享字节预算截断后第二槽 pending 必须回填重试"
        );
        assert_eq!(
            snapshot.stats.bytes,
            2 * 1024 * 1024,
            "父统计只包含实际探测字节"
        );
    }

    #[tokio::test]
    async fn detect_parent_stats_bytes_sum_children_without_double_counting() {
        let mut config = two_source_detect_config();
        config.quality.budget_mb_per_run = 0;
        let fixture = DetectFixture::new(config);
        seed_two_source_detect(&fixture);
        let fake = Arc::new(FakeProber::new());
        install_prober(&fixture, fake.clone());
        let run_id = format!("run-{}", uuid::Uuid::new_v4());
        let (_, snapshot) = run_parent_children(
            &fixture,
            periodic_parent(&run_id, crate::quality::state::RunScope::All, fixture.now),
            two_source_slots(),
        )
        .await;
        assert_eq!(snapshot.state, ParentState::Done);
        assert_eq!(
            fake.calls.load(Ordering::SeqCst),
            2,
            "两个源槽各真实探测一次"
        );
        assert_eq!(
            snapshot.stats.bytes, 2048,
            "父统计应为两个子任务各 1024 字节之和，不得读取共享累计值翻倍"
        );
        let summary: serde_json::Value = serde_json::from_str(
            &fixture
                .meta("last_run_summary")
                .expect("周期父运行写入 last_run_summary"),
        )
        .expect("解析运行摘要");
        assert_eq!(summary["bytes"], 2048, "运行摘要字节与父统计一致");
    }

    #[tokio::test]
    async fn cold_ffprobe_cache_still_admits_materialized_channel() {
        let mut config = detect_config();
        config.quality.ffprobe = true;
        config
            .groups
            .push(detect_group("g1", "s1", "c1", "k1", "http://up/c1.m3u8"));
        let fixture = DetectFixture::new(config);
        let tools = fixture.dir.join("tools");
        std::fs::create_dir_all(&tools).expect("建工具目录");
        let script = tools.join("ffprobe");
        std::fs::write(&script, b"#!/bin/sh\necho 'ffprobe version 6.0'\n").expect("写 ffprobe");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut permissions = std::fs::metadata(&script).expect("属性").permissions();
            permissions.set_mode(0o755);
            std::fs::set_permissions(&script, permissions).expect("设权限");
        }
        assert!(
            (*fixture.state.ffprobe_ready.try_read().expect("缓存锁")).is_none(),
            "测试开始时 ffprobe 缓存应为冷"
        );
        fixture.seed_source_state("s1", "inc", 1);
        let fake = Arc::new(FakeProber::new());
        install_prober(&fixture, fake.clone());
        let run_id = format!("run-ffprobe-{}", uuid::Uuid::new_v4());
        let (_, snapshot) = run_parent_children(
            &fixture,
            periodic_parent(
                &run_id,
                crate::quality::state::RunScope::Source("s1".into()),
                fixture.now,
            ),
            vec![SlotKey::Source("s1".into())],
        )
        .await;
        assert_eq!(snapshot.state, ParentState::Done);
        assert_eq!(snapshot.stats.admitted, 1, "冷缓存预热后指纹应一致");
        let result = fixture.result("sync:s1:k1").expect("物化频道结果");
        assert_eq!(result.action, "admitted");
        assert_eq!(
            *fixture.state.ffprobe_ready.read().await,
            Some(true),
            "ffprobe 就绪状态已缓存"
        );
    }

    #[tokio::test]
    async fn manual_parent_commit_does_not_touch_periodic_meta() {
        let mut config = detect_config();
        config
            .groups
            .push(detect_group("g1", "s1", "c1", "k1", "http://up/c1.m3u8"));
        let fixture = DetectFixture::new(config);
        fixture.seed_source_state("s1", "inc", 1);
        fixture
            .state
            .quality_store
            .meta_set("last_run_at", "111")
            .expect("写 last_run_at");
        fixture
            .state
            .quality_store
            .meta_set("next_run_at", "222")
            .expect("写 next_run_at");
        let fake = Arc::new(FakeProber::new());
        install_prober(&fixture, fake.clone());
        let run_id = format!("q-{}", uuid::Uuid::new_v4());
        let parent = crate::quality::queue::ParentRun {
            run_id: run_id.clone(),
            trigger: crate::quality::engine::RunTrigger::Manual,
            scope: crate::quality::state::RunScope::Source("s1".into()),
            kind: crate::quality::queue::ParentKind::Manual,
            state: ParentState::Queued,
            cancel: CancelFlag::new(),
            created_at: fixture.now,
            started_at: None,
            finished_at: None,
            children: std::collections::BTreeMap::new(),
            stats: TaskStats::default(),
            bypass_cache: true,
            include_not_due: true,
            measure_only: false,
        };
        let (run_id, snapshot) =
            run_parent_children(&fixture, parent, vec![SlotKey::Source("s1".into())]).await;
        assert_eq!(snapshot.state, ParentState::Done);
        assert_eq!(
            fixture.result("sync:s1:k1").expect("结果").action,
            "admitted"
        );
        assert_eq!(
            fixture.meta("last_run_id").as_deref(),
            Some(run_id.as_str())
        );
        let summary: serde_json::Value =
            serde_json::from_str(&fixture.meta("last_run_summary").expect("运行摘要"))
                .expect("摘要 JSON");
        assert_eq!(summary["tested"], 1);
        assert_eq!(summary["admitted"], 1);
        assert_eq!(fixture.meta("last_run_at").as_deref(), Some("111"));
        assert_eq!(fixture.meta("next_run_at").as_deref(), Some("222"));
    }

    #[tokio::test]
    async fn quality_disabled_manual_measure_only_skips_sync_results() {
        let mut config = detect_config();
        config.quality.enabled = false;
        config
            .groups
            .push(detect_group("g1", "s1", "c1", "k1", "http://up/c1.m3u8"));
        config.groups.push(Group {
            id: "gm".into(),
            name: "手动组".into(),
            offline_on_fail: true,
            channels: vec![Channel {
                id: "m1".into(),
                name: "手动频道".into(),
                url: "http://up/m1.m3u8".into(),
                ..Channel::default()
            }],
            ..Group::default()
        });
        let fixture = DetectFixture::new(config);
        fixture.seed_source_state("s1", "inc", 1);
        let fake = Arc::new(FakeProber::new());
        install_prober(&fixture, fake.clone());
        let before = serde_json::to_value(fixture.state.snapshot().as_ref()).expect("配置快照");
        let enqueue = crate::quality::schedule::enqueue_manual_run(
            &fixture.state,
            crate::quality::state::RunScope::All,
            true,
        )
        .expect("手动只测测量入队");
        assert!(enqueue.measure_only);
        assert!(enqueue.bypass_cache);
        assert_eq!(enqueue.position, 0);
        assert_eq!(enqueue.queued, 0);
        let queue = fixture.state.quality_queue.clone();
        let mut ready = false;
        for _ in 0..4 {
            let Some(dispatched) = queue.try_dispatch(fixture.now) else {
                break;
            };
            let report = execute_task(&fixture.state, dispatched).await;
            let task_id = report.task_id.clone();
            let generation = report.generation;
            let outcome = queue.finish(&task_id, generation, report, fixture.now);
            if let Some(parent_id) = outcome.parent_ready.as_deref() {
                assert_eq!(parent_id, enqueue.run_id);
                let runner = RealTaskRunner {
                    state: Arc::downgrade(&fixture.state),
                };
                runner.after_finish(&outcome, &queue).await;
                ready = true;
                break;
            }
        }
        assert!(ready, "手动父运行应完成");
        assert_eq!(
            queue
                .parent_snapshot(&enqueue.run_id, fixture.now)
                .expect("父运行")
                .state,
            ParentState::Done
        );
        assert!(
            fixture.result("sync:s1:k1").is_none(),
            "质量关闭时同步频道只测量，不写结果"
        );
        let manual = fixture.result("channel:gm/m1").expect("手动频道结果");
        assert_eq!(manual.action, "kept");
        assert_eq!(manual.scope, "manual");
        assert!(
            fixture.state.quality.get("gm", "m1").is_none(),
            "仅测量不写手动频道内存状态"
        );
        let after = serde_json::to_value(fixture.state.snapshot().as_ref()).expect("配置快照");
        assert_eq!(before, after, "measure_only 不得改配置");
    }

    fn materialized_group(gid: &str, source_id: &str, cid: &str, key: &str, url: &str) -> Group {
        detect_group(gid, source_id, cid, key, url)
    }

    fn removal_paused_result(
        config: &Config,
        group: &Group,
        channel: &Channel,
        guard_scope: &str,
        attempts: u32,
        now: i64,
    ) -> crate::quality::store::QualityResult {
        let probe = ProbeSignature::from_config(config, false);
        let rules = crate::quality::rules::effective_rules(config, group, channel);
        crate::quality::store::QualityResult {
            key: format!("sync:{}:{}", channel.source_id, channel.source_key),
            scope: "sync".into(),
            source_id: channel.source_id.clone(),
            source_key: channel.source_key.clone(),
            gid: group.id.clone(),
            cid: channel.id.clone(),
            name: channel.name.clone(),
            target_group: group.name.clone(),
            url_hash: url_hash_hex(&channel.url),
            action: "removal_paused".into(),
            reason: "unreachable".into(),
            ok: false,
            checked_at: now - 100,
            next_check_at: now - 10,
            rule_hash: rule_hash(&rules, &probe),
            measured_at: now - 100,
            source_generation: 1,
            attempts,
            guard_scope: guard_scope.into(),
            ..crate::quality::store::QualityResult::default()
        }
    }

    #[tokio::test]
    async fn materialized_removal_paused_is_retried_under_original_guard_scope() {
        let mut config = detect_config();
        config.quality.guard_enabled = true;
        config.quality.min_remove_count = 1;
        config.quality.max_remove_ratio = 0.5;
        config.playlist.sources.push(PlaylistSource {
            id: "s2".into(),
            enabled: true,
            mode: "sync".into(),
            ..PlaylistSource::default()
        });
        config.groups.push(materialized_group(
            "g1",
            "s1",
            "c1",
            "k1",
            "http://up/c1.m3u8",
        ));
        config.groups.push(materialized_group(
            "g2",
            "s2",
            "c2",
            "k2",
            "http://up/c2.m3u8",
        ));
        let fixture = DetectFixture::new(config);
        fixture.seed_source_state("s1", "inc1", 1);
        fixture.seed_source_state("s2", "inc2", 1);
        let config = fixture.state.snapshot();
        let group1 = config.group("g1").expect("g1").clone();
        let channel1 = group1.channels[0].clone();
        let group2 = config.group("g2").expect("g2").clone();
        let channel2 = group2.channels[0].clone();
        fixture.put_result(&removal_paused_result(
            &config,
            &group1,
            &channel1,
            "source",
            1,
            fixture.now,
        ));
        fixture.put_result(&removal_paused_result(
            &config,
            &group2,
            &channel2,
            "all",
            1,
            fixture.now,
        ));
        let work = crate::quality::schedule::build_detect_work(
            &fixture.state,
            &config,
            &crate::quality::state::RunScope::Source("s1".into()),
            TaskTrigger::Periodic,
            false,
            false,
            fixture.now,
        )
        .expect("源检测工作项");
        let keys: Vec<&str> = work
            .iter()
            .flat_map(|(_, items)| items.iter())
            .map(|item| item.candidate.key.as_str())
            .collect();
        assert!(
            keys.contains(&"sync:s1:k1"),
            "source guard 结果由源检测重试"
        );
        assert!(
            !keys.contains(&"sync:s2:k2"),
            "all guard 结果不得由源检测重试"
        );
        let work_s2 = crate::quality::schedule::build_detect_work(
            &fixture.state,
            &config,
            &crate::quality::state::RunScope::Source("s2".into()),
            TaskTrigger::Periodic,
            false,
            false,
            fixture.now,
        )
        .expect("s2 源检测工作项");
        assert!(work_s2
            .iter()
            .flat_map(|(_, items)| items.iter())
            .all(|item| item.candidate.key != "sync:s2:k2"));
        let work_all = crate::quality::schedule::build_detect_work(
            &fixture.state,
            &config,
            &crate::quality::state::RunScope::All,
            TaskTrigger::Periodic,
            false,
            false,
            fixture.now,
        )
        .expect("全部检测工作项");
        let all_keys: Vec<&str> = work_all
            .iter()
            .flat_map(|(_, items)| items.iter())
            .map(|item| item.candidate.key.as_str())
            .collect();
        assert!(all_keys.contains(&"sync:s1:k1"));
        assert!(all_keys.contains(&"sync:s2:k2"));

        install_prober(&fixture, Arc::new(UnreachableProber));
        let source_run = format!("run-source-{}", uuid::Uuid::new_v4());
        let (_, source_snapshot) = run_parent_children(
            &fixture,
            periodic_parent(
                &source_run,
                crate::quality::state::RunScope::Source("s1".into()),
                fixture.now,
            ),
            vec![SlotKey::Source("s1".into())],
        )
        .await;
        assert_eq!(source_snapshot.state, ParentState::Done);
        let source_result = fixture.result("sync:s1:k1").expect("源重试结果");
        assert_eq!(source_result.action, "removal_paused");
        assert_eq!(source_result.guard_scope, "source");
        assert_eq!(source_result.attempts, 2);
        assert!(source_result.next_check_at > fixture.now);
        assert!(fixture
            .state
            .snapshot()
            .groups
            .iter()
            .flat_map(|group| group.channels.iter())
            .any(|channel| channel.id == "c1"));

        let all_run = format!("run-all-{}", uuid::Uuid::new_v4());
        let (_, all_snapshot) = run_parent_children(
            &fixture,
            periodic_parent(&all_run, crate::quality::state::RunScope::All, fixture.now),
            vec![SlotKey::Source("s2".into())],
        )
        .await;
        assert_eq!(all_snapshot.state, ParentState::Done);
        let all_result = fixture.result("sync:s2:k2").expect("全局重试结果");
        assert_eq!(all_result.action, "removal_paused");
        assert_eq!(all_result.guard_scope, "all");
        assert_eq!(all_result.attempts, 2);
        assert!(all_result.next_check_at > fixture.now);
        assert!(fixture
            .state
            .snapshot()
            .groups
            .iter()
            .flat_map(|group| group.channels.iter())
            .any(|channel| channel.id == "c2"));
    }

    #[tokio::test]
    async fn detect_work_for_source_group_and_source_channel_includes_pending() {
        let mut config = detect_config();
        config.playlist.sources.push(PlaylistSource {
            id: "s2".into(),
            enabled: true,
            mode: "sync".into(),
            ..PlaylistSource::default()
        });
        let mut news = detect_group("g_news", "s1", "c_news", "k_news", "http://up/news.m3u8");
        news.channels[0].extra.insert(
            "group_title".into(),
            serde_json::Value::String("新闻".into()),
        );
        let mut sports = detect_group(
            "g_sports",
            "s1",
            "c_sports",
            "k_sports",
            "http://up/sports.m3u8",
        );
        sports.channels[0].extra.insert(
            "group_title".into(),
            serde_json::Value::String("体育".into()),
        );
        let mut other_source = detect_group("g_s2", "s2", "c_s2", "k_s2", "http://up/s2.m3u8");
        other_source.channels[0].extra.insert(
            "group_title".into(),
            serde_json::Value::String("新闻".into()),
        );
        config.groups.push(news);
        config.groups.push(sports);
        config.groups.push(other_source);
        let fixture = DetectFixture::new(config);
        let state_row = fixture.seed_source_state("s1", "inc", 1);
        let payload = |key: &str, source_group: &str, merge_id: &str| PendingPayload {
            channel: PlannedChannel {
                key: key.into(),
                id_base: format!("id-{key}"),
                name: format!("频道{key}"),
                source_name: format!("频道{key}"),
                rule_key: format!("id:{key}"),
                output_hidden: false,
                match_rule: String::new(),
                url: format!("http://up/{key}.m3u8"),
                source_group: source_group.into(),
                target: format!("group:{source_group}"),
                tvg_id: None,
                tvg_name: None,
                tvg_logo: None,
                headers: Vec::new(),
                dash: false,
            },
            group: PlannedGroup {
                original: source_group.into(),
                target: format!("group:{source_group}"),
                name: source_group.into(),
                merge_id: merge_id.into(),
                count: 1,
                quality: None,
            },
        };
        let new_pending =
            |key: &str, source_group: &str, merge_id: &str, next_due: i64| NewPending {
                source_id: "s1".into(),
                incarnation: state_row.incarnation.clone(),
                generation: state_row.generation,
                kind: PendingKind::New,
                existing_gid: String::new(),
                existing_cid: String::new(),
                existing_key: String::new(),
                existing_url_hash: String::new(),
                planned_key: key.into(),
                candidate_fingerprint: format!("pending-{key}"),
                payload_version: PENDING_PAYLOAD_VERSION,
                payload: serde_json::to_string(&payload(key, source_group, merge_id))
                    .expect("序列化载荷"),
                plan_hash: state_row.plan_hash.clone(),
                state: PendingState::AwaitingProbe,
                attempts: 0,
                guard_scope: GuardScope::Source,
                next_due,
            };
        let rows = [
            new_pending("k_due", "新闻", "g_news", fixture.now - 10),
            new_pending("k_later", "新闻", "g_news", fixture.now + 9_999),
            new_pending("k_sports_pending", "体育", "g_sports", fixture.now - 10),
            new_pending("k_finance", "金融", "g_missing", fixture.now - 10),
        ];
        {
            let mut conn = fixture
                .state
                .conn
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            let tx = conn.transaction().expect("事务");
            TaskStore::replace_source_pending_tx(&tx, "s1", &rows).expect("写入 pending");
            tx.commit().expect("提交");
        }
        let config = fixture.state.snapshot();
        let state = &fixture.state;
        let now = fixture.now;

        let group_scope = crate::quality::state::RunScope::UpstreamGroup {
            source_id: "s1".into(),
            name: "新闻".into(),
        };
        let periodic = crate::quality::schedule::build_detect_work(
            state,
            &config,
            &group_scope,
            TaskTrigger::Periodic,
            false,
            false,
            now,
        )
        .expect("源分组周期工作项");
        let by_slot: std::collections::BTreeMap<SlotKey, Vec<WorkItem>> =
            periodic.into_iter().collect();
        assert_eq!(
            by_slot.keys().cloned().collect::<Vec<_>>(),
            vec![SlotKey::Source("s1".into())],
            "源分组范围只生成源槽"
        );
        let periodic_keys: Vec<&str> = by_slot
            .get(&SlotKey::Source("s1".into()))
            .expect("源槽")
            .iter()
            .map(|item| item.candidate.key.as_str())
            .collect();
        assert!(periodic_keys.contains(&"sync:s1:k_news"));
        assert!(periodic_keys.contains(&"k_due"), "周期取到期 pending");
        assert!(
            !periodic_keys.contains(&"k_later"),
            "周期不取未到期 pending"
        );
        assert!(!periodic_keys.contains(&"k_sports_pending"), "分组不匹配");
        assert!(
            !periodic_keys.contains(&"sync:s1:k_sports"),
            "物化频道分组不匹配"
        );
        assert!(!periodic_keys.contains(&"sync:s2:k_s2"), "他源频道不参与");

        let manual = crate::quality::schedule::build_detect_work(
            state,
            &config,
            &group_scope,
            TaskTrigger::Manual,
            true,
            false,
            now,
        )
        .expect("源分组手动工作项");
        let manual_keys: Vec<&str> = manual
            .iter()
            .flat_map(|(_, items)| items.iter())
            .map(|item| item.candidate.key.as_str())
            .collect();
        assert!(manual_keys.contains(&"k_later"), "手动取全部 pending");
        assert!(manual_keys.contains(&"k_due"));
        assert!(!manual_keys.contains(&"k_sports_pending"));
        assert!(!manual_keys.contains(&"sync:s1:k_sports"));

        let channel_scope = crate::quality::state::RunScope::SourceKey {
            source_id: "s1".into(),
            key: "k_later".into(),
        };
        let channel_periodic = crate::quality::schedule::build_detect_work(
            state,
            &config,
            &channel_scope,
            TaskTrigger::Periodic,
            false,
            false,
            now,
        )
        .expect("源频道周期工作项");
        assert!(
            channel_periodic
                .iter()
                .flat_map(|(_, items)| items.iter())
                .next()
                .is_none(),
            "源频道周期只取到期对象"
        );
        let channel_manual = crate::quality::schedule::build_detect_work(
            state,
            &config,
            &channel_scope,
            TaskTrigger::Manual,
            true,
            false,
            now,
        )
        .expect("源频道手动工作项");
        let channel_manual_keys: Vec<&str> = channel_manual
            .iter()
            .flat_map(|(_, items)| items.iter())
            .map(|item| item.candidate.key.as_str())
            .collect();
        assert_eq!(
            channel_manual_keys,
            vec!["k_later"],
            "源频道只取匹配的 pending"
        );

        let materialized_scope = crate::quality::state::RunScope::SourceKey {
            source_id: "s1".into(),
            key: "k_news".into(),
        };
        let materialized = crate::quality::schedule::build_detect_work(
            state,
            &config,
            &materialized_scope,
            TaskTrigger::Periodic,
            false,
            false,
            now,
        )
        .expect("源频道物化工作项");
        let materialized_keys: Vec<&str> = materialized
            .iter()
            .flat_map(|(_, items)| items.iter())
            .map(|item| item.candidate.key.as_str())
            .collect();
        assert_eq!(
            materialized_keys,
            vec!["sync:s1:k_news"],
            "源频道只取匹配的物化频道"
        );

        let finance_scope = crate::quality::state::RunScope::UpstreamGroup {
            source_id: "s1".into(),
            name: "金融".into(),
        };
        let finance_key_scope = crate::quality::state::RunScope::SourceKey {
            source_id: "s1".into(),
            key: "k_finance".into(),
        };
        let finance_work = crate::quality::schedule::build_detect_work(
            state,
            &config,
            &finance_scope,
            TaskTrigger::Manual,
            true,
            false,
            now,
        )
        .expect("仅有 pending 的源分组工作项");
        let finance_items: Vec<&WorkItem> = finance_work
            .iter()
            .flat_map(|(_, items)| items.iter())
            .collect();
        assert_eq!(finance_items.len(), 1);
        assert_eq!(finance_items[0].candidate.key, "k_finance");
        assert_eq!(finance_items[0].class, WorkItemClass::PendingNew);
        let finance_enqueue =
            crate::quality::schedule::enqueue_manual_run(state, finance_scope.clone(), true)
                .expect("仅有 pending 的源分组可创建父运行");
        let after = crate::schedule::now_epoch();
        let parent = state
            .quality_queue
            .parent_snapshot(&finance_enqueue.run_id, after)
            .expect("父运行");
        assert_eq!(parent.scope, finance_scope);
        assert!(parent
            .children
            .iter()
            .any(|child| child.slot == SlotKey::Source("s1".into())));
        let key_enqueue =
            crate::quality::schedule::enqueue_manual_run(state, finance_key_scope.clone(), true)
                .expect("仅有 pending 的源频道可创建父运行");
        let key_after = crate::schedule::now_epoch();
        let key_parent = state
            .quality_queue
            .parent_snapshot(&key_enqueue.run_id, key_after)
            .expect("源频道父运行");
        assert_eq!(key_parent.scope, finance_key_scope);
        assert!(key_parent
            .children
            .iter()
            .any(|child| child.slot == SlotKey::Source("s1".into())));
    }

    #[tokio::test]
    async fn prepare_probe_returns_resolved_url_and_resolver_fingerprint() {
        use crate::config::model::{Channel, Group};
        use crate::quality::{admission::url_hash_hex, gate};

        let dir = std::env::temp_dir().join(format!("tvb-prepare-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(dir.join("resolvers")).expect("建目录");
        let mut config = Config::default();
        config.cache.disk_path = dir.to_string_lossy().into_owned();
        config.quality.enabled = true;
        config.quality.probe_mode = "reachability".into();
        let channel = Channel {
            id: "c1".into(),
            name: "频道".into(),
            url: "http://up/live.m3u8".into(),
            source_id: "s1".into(),
            source_key: "k1".into(),
            sync_follow: true,
            ..Channel::default()
        };
        config.groups.push(Group {
            id: "g1".into(),
            name: "组".into(),
            channels: vec![channel.clone()],
            ..Group::default()
        });
        let state = Arc::new(
            AppState::new(
                dir.join("tvb.db"),
                config.clone(),
                Arc::new(crate::logging::RingBuffer::default()),
            )
            .expect("创建状态"),
        );
        let candidate = Candidate {
            key: "sync:s1:k1".into(),
            scope: CandidateScope::Sync,
            source_id: "s1".into(),
            source_key: "k1".into(),
            gid: "g1".into(),
            cid: "c1".into(),
            name: "频道".into(),
            target_group: "组".into(),
            source_name: String::new(),
            source_group: String::new(),
            tvg_id: String::new(),
            url: channel.url.clone(),
            existing_url: None,
            headers: Vec::new(),
            proxy: None,
            rules: crate::quality::rules::EffectiveRules::default(),
            url_hash: url_hash_hex(&channel.url),
            is_url_change: true,
            sync_follow: true,
            offline_on_fail: false,
            interval_secs: 6 * 3_600,
            previous_first_fail_at: None,
        };

        let plain = gate::prepare_probe(&state, &config, &candidate, true).await;
        assert_eq!(plain.probe_url, candidate.url, "无脚本沿用配置 URL");
        assert!(!plain.resolver_fingerprint.is_empty());
        let mut changed_url = candidate.clone();
        changed_url.url = "http://up/other.m3u8".into();
        let other_url = gate::prepare_probe(&state, &config, &changed_url, false).await;
        assert_ne!(
            plain.resolver_fingerprint, other_url.resolver_fingerprint,
            "配置 URL 进入解析指纹"
        );

        let mut script_config = config.clone();
        script_config.groups[0].channels[0]
            .extra
            .insert("resolver_script".into(), serde_json::json!("resolve.py"));
        script_config.groups[0].channels[0]
            .extra
            .insert("resolver_arg".into(), serde_json::json!("a"));
        std::fs::write(
            dir.join("resolvers/resolve.py"),
            "print('http://resolved/live.m3u8')\n",
        )
        .expect("写脚本");
        let with_script = gate::prepare_probe(&state, &script_config, &candidate, false).await;
        assert_ne!(
            with_script.resolver_fingerprint, plain.resolver_fingerprint,
            "脚本进入解析指纹"
        );
        let mut other_arg = script_config.clone();
        other_arg.groups[0].channels[0]
            .extra
            .insert("resolver_arg".into(), serde_json::json!("b"));
        let with_arg = gate::prepare_probe(&state, &other_arg, &candidate, false).await;
        assert_ne!(
            with_arg.resolver_fingerprint, with_script.resolver_fingerprint,
            "参数进入解析指纹"
        );
        let resolved = gate::prepare_probe(&state, &script_config, &candidate, true).await;
        assert_eq!(resolved.probe_url, "http://resolved/live.m3u8");
        let script_changed_url =
            gate::prepare_probe(&state, &script_config, &changed_url, false).await;
        assert_ne!(
            script_changed_url.resolver_fingerprint, with_script.resolver_fingerprint,
            "指纹覆盖脚本与配置 URL"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn fail_stored() -> StoredMeasurement {
        StoredMeasurement {
            reachable: false,
            probe_error: false,
            error: Some("连接失败".into()),
            http_status: None,
            delay_ms: None,
            speed_mib: None,
            width: None,
            height: None,
            bytes: 0,
            complete: true,
        }
    }

    async fn run_probe_and_commit(
        fixture: &ProbeFixture,
        items: Vec<WorkItem>,
        task: &Task,
        fake: Arc<FakeProber>,
    ) -> (ProbeOutcome, TaskReport) {
        let budget = fixture.budget(task);
        let outcome = run_probe(fixture, items, task, budget, fake).await;
        let report = crate::quality::commit::commit_single(
            &fixture.state,
            task,
            &outcome.samples,
            outcome.stop,
            crate::schedule::now_epoch(),
        )
        .await;
        (outcome, report)
    }

    #[tokio::test]
    async fn real_probe_fresh_measurement_overrides_stale_ledger_row() {
        let fixture = ProbeFixture::new(1);
        fixture.seed_source_state();
        let rows = fixture.seed_pending(&[fixture_pending(&fixture, "k1", "http://up/1.m3u8")]);
        let items = fixture.work_items(&rows);
        let fingerprint = items[0].candidate_fingerprint.clone().expect("候选指纹");
        let probe = ProbeSignature::from_config(fixture.config.as_ref(), false);
        let stale = StoredMeasurement {
            reachable: false,
            probe_error: false,
            error: Some("旧测量".into()),
            http_status: Some(503),
            delay_ms: Some(999),
            speed_mib: Some(1.0),
            width: Some(320),
            height: Some(240),
            bytes: 7,
            complete: true,
        };
        fixture.put_ledger(&LedgerRow {
            source_id: "s1".into(),
            incarnation: "inc".into(),
            candidate_fingerprint: fingerprint.clone(),
            source_key: "k1".into(),
            url_hash: items[0].candidate.url_hash.clone(),
            rule_hash: rule_hash(&items[0].candidate.rules, &probe),
            probe_fingerprint: probe_fingerprint(&probe),
            status: LedgerStatus::Measured,
            attempts: 0,
            checked_at: fixture.now - 10 * 3_600,
            next_check_at: 0,
            measurement: serde_json::to_string(&stale).expect("序列化旧测量"),
        });
        let task = fixture.task();
        let fake = Arc::new(FakeProber::new());
        let (outcome, report) = run_probe_and_commit(&fixture, items, &task, fake.clone()).await;
        assert_eq!(fake.calls.load(Ordering::SeqCst), 1, "过期账本必须真实探测");
        assert_eq!(report.disposition, TaskDisposition::Done);
        assert_eq!(outcome.samples.len(), 1);
        let sample = &outcome.samples[0];
        assert_eq!(sample.class, SampleClass::RealProbe);
        let fresh = sample
            .measurement
            .as_ref()
            .expect("真实探测样本必须携带本次测量");
        assert_eq!(fresh.delay_ms, Some(12));
        assert_eq!(fresh.speed_mib, Some(5.0));
        let result = fixture
            .state
            .quality_store
            .get("sync:s1:k1")
            .expect("查询结果")
            .expect("结果已写入");
        assert_eq!(result.action, "admitted");
        assert_eq!(result.delay_ms, Some(12), "结果不得使用旧账本延迟");
        assert_eq!(result.speed_kib, Some(5 * 1024), "结果不得使用旧账本速率");
        assert_eq!(result.http_status, Some(200));
        let ledger = fixture
            .state
            .task_store
            .ledger_get("s1", "inc", &fingerprint)
            .expect("查询账本")
            .expect("账本已更新");
        let stored: StoredMeasurement =
            serde_json::from_str(&ledger.measurement).expect("解析账本测量");
        assert_eq!(stored.delay_ms, Some(12));
        assert_eq!(stored.speed_mib, Some(5.0));
    }

    #[tokio::test]
    async fn probe_task_uses_cached_pass_without_prober_and_marks_cached() {
        let fixture = ProbeFixture::new_cached(1);
        fixture.seed_source_state();
        let rows = fixture.seed_pending(&[fixture_pending(&fixture, "k1", "http://up/1.m3u8")]);
        let items = fixture.work_items(&rows);
        let fingerprint = items[0].candidate_fingerprint.clone().expect("指纹");
        let (key, required, prepared) = prepared_flight(&fixture, &items[0]).await;
        let cached_at = fixture.now - 30;
        seed_cached_measurement(
            &fixture,
            key,
            required,
            prepared.mode,
            pass_stored(),
            cached_at,
        );
        let task = fixture.task();
        let fake = Arc::new(FakeProber::new());
        let (outcome, report) = run_probe_and_commit(&fixture, items, &task, fake.clone()).await;
        assert_eq!(
            fake.calls.load(Ordering::SeqCst),
            0,
            "缓存命中不得调用 Prober"
        );
        assert_eq!(outcome.samples.len(), 1);
        let sample = &outcome.samples[0];
        assert_eq!(sample.class, SampleClass::CacheReuse);
        assert_eq!(sample.measured_at, cached_at);
        assert_eq!(fixture.state.probe_cache.stats().hits, 1);
        assert_eq!(report.disposition, TaskDisposition::Done);
        let result = fixture
            .state
            .quality_store
            .get("sync:s1:k1")
            .expect("查询结果")
            .expect("结果已写入");
        assert_eq!(result.action, "admitted");
        assert!(result.cached, "缓存复用结果必须标记 cached");
        assert_eq!(result.measured_at, cached_at);
        assert_eq!(result.next_check_at, cached_at + 6 * 3_600);
        assert!(
            fixture
                .state
                .task_store
                .ledger_get("s1", "inc", &fingerprint)
                .expect("查询账本")
                .is_none(),
            "缓存命中不得新增或推进账本"
        );
    }

    #[tokio::test]
    async fn cached_failed_verdict_triggers_real_probe() {
        let fixture = ProbeFixture::new_cached(1);
        fixture.seed_source_state();
        let rows = fixture.seed_pending(&[fixture_pending(&fixture, "k1", "http://up/1.m3u8")]);
        let items = fixture.work_items(&rows);
        let fingerprint = items[0].candidate_fingerprint.clone().expect("指纹");
        let (key, required, prepared) = prepared_flight(&fixture, &items[0]).await;
        let cached_at = fixture.now - 40;
        seed_cached_measurement(
            &fixture,
            key,
            required,
            prepared.mode,
            fail_stored(),
            cached_at,
        );
        let task = fixture.task();
        let mut fake = FakeProber::new();
        fake.fail = true;
        let fake = Arc::new(fake);
        let (outcome, report) = run_probe_and_commit(&fixture, items, &task, fake.clone()).await;
        assert_eq!(
            fake.calls.load(Ordering::SeqCst),
            1,
            "缓存判定失败必须真实探测"
        );
        assert_eq!(outcome.samples.len(), 1);
        let sample = &outcome.samples[0];
        assert_eq!(sample.class, SampleClass::RealProbe);
        assert_ne!(sample.measured_at, cached_at);
        assert_eq!(report.stats.real_probes, 1, "guard 真实样本计入真实探测");
        let result = fixture
            .state
            .quality_store
            .get("sync:s1:k1")
            .expect("查询结果")
            .expect("结果已写入");
        assert_eq!(result.action, "rejected");
        assert!(!result.cached);
        assert_eq!(result.measured_at, sample.measured_at);
        let ledger = fixture
            .state
            .task_store
            .ledger_get("s1", "inc", &fingerprint)
            .expect("查询账本")
            .expect("账本 verdict");
        assert_eq!(ledger.status, LedgerStatus::Rejected);
        let stored: StoredMeasurement =
            serde_json::from_str(&ledger.measurement).expect("解析测量");
        assert_eq!(
            stored.error.as_deref(),
            Some("连接失败"),
            "账本基于真实探测"
        );
    }

    #[tokio::test]
    async fn cache_hit_failure_reroute_counts_as_miss_and_success_hit_counts_as_hit() {
        // 成功命中计 hit。
        {
            let fixture = ProbeFixture::new_cached(1);
            let rows = fixture.seed_pending(&[fixture_pending(&fixture, "k1", "http://up/1.m3u8")]);
            let items = fixture.work_items(&rows);
            let (key, required, prepared) = prepared_flight(&fixture, &items[0]).await;
            seed_cached_measurement(
                &fixture,
                key,
                required,
                prepared.mode,
                pass_stored(),
                fixture.now - 10,
            );
            let task = fixture.task();
            let budget = fixture.budget(&task);
            let fake = Arc::new(FakeProber::new());
            let outcome = run_probe(&fixture, items, &task, budget, fake.clone()).await;
            assert_eq!(fake.calls.load(Ordering::SeqCst), 0);
            assert_eq!(outcome.samples.len(), 1);
            let stats = fixture.state.probe_cache.stats();
            assert_eq!(stats.hits, 1, "成功命中计 hit");
            assert_eq!(stats.misses, 0);
            assert_eq!(stats.single_flight_merged, 0);
        }
        // 命中判定失败后转真实探测计 miss，不计 hit。
        {
            let fixture = ProbeFixture::new_cached(1);
            let rows = fixture.seed_pending(&[fixture_pending(&fixture, "k1", "http://up/1.m3u8")]);
            let items = fixture.work_items(&rows);
            let (key, required, prepared) = prepared_flight(&fixture, &items[0]).await;
            seed_cached_measurement(
                &fixture,
                key,
                required,
                prepared.mode,
                fail_stored(),
                fixture.now - 10,
            );
            let task = fixture.task();
            let budget = fixture.budget(&task);
            let fake = Arc::new(FakeProber::new());
            let outcome = run_probe(&fixture, items, &task, budget, fake.clone()).await;
            assert_eq!(fake.calls.load(Ordering::SeqCst), 1);
            assert_eq!(outcome.samples.len(), 1);
            assert_eq!(outcome.samples[0].class, SampleClass::RealProbe);
            let stats = fixture.state.probe_cache.stats();
            assert_eq!(stats.hits, 0, "失败命中改计 miss");
            assert_eq!(stats.misses, 1);
            assert_eq!(stats.entries, 1);
        }
    }

    #[tokio::test]
    async fn manual_bypass_skips_ledger_cache_and_single_flight() {
        let fixture = ProbeFixture::new_cached(1);
        fixture.seed_source_state();
        let rows = fixture.seed_pending(&[fixture_pending(&fixture, "k1", "http://up/1.m3u8")]);
        let items = fixture.work_items(&rows);
        let fingerprint = items[0].candidate_fingerprint.clone().expect("指纹");
        let (key, required, prepared) = prepared_flight(&fixture, &items[0]).await;
        let _inflight = match fixture.state.probe_cache.join_flight(
            key.clone(),
            required,
            false,
            Instant::now(),
        ) {
            FlightTicket::Leader(leader) => leader,
            _ => panic!("预置 single-flight 应返回 Leader"),
        };
        let cached_at = fixture.now - 60;
        seed_cached_measurement(
            &fixture,
            key.clone(),
            required,
            prepared.mode,
            pass_stored(),
            cached_at,
        );
        let config = fixture.state.snapshot();
        let probe = ProbeSignature::from_config(&config, false);
        fixture.put_ledger(&LedgerRow {
            source_id: "s1".into(),
            incarnation: "inc".into(),
            candidate_fingerprint: fingerprint.clone(),
            source_key: "k1".into(),
            url_hash: items[0].candidate.url_hash.clone(),
            rule_hash: rule_hash(&items[0].candidate.rules, &probe),
            probe_fingerprint: probe_fingerprint(&probe),
            status: LedgerStatus::Admitted,
            attempts: 0,
            checked_at: fixture.now,
            next_check_at: fixture.now + 6 * 3_600,
            measurement: serde_json::to_string(&pass_stored()).expect("序列化测量"),
        });
        let mut task = fixture.task();
        task.bypass_cache = true;
        let fake = Arc::new(FakeProber::new());
        let (outcome, report) = run_probe_and_commit(&fixture, items, &task, fake.clone()).await;
        assert_eq!(
            fake.calls.load(Ordering::SeqCst),
            1,
            "bypass 必须独立真实探测"
        );
        assert_eq!(outcome.samples.len(), 1);
        let sample = &outcome.samples[0];
        assert_eq!(sample.class, SampleClass::RealProbe);
        assert!(sample.measured_at >= fixture.now);
        assert_ne!(sample.measured_at, cached_at);
        let stats = fixture.state.probe_cache.stats();
        assert_eq!(stats.bypassed, 1);
        assert_eq!(stats.single_flight_merged, 0, "bypass 不加入等待者");
        let hit =
            fixture
                .state
                .probe_cache
                .get(&key, Instant::now(), fixture.state.probe_cache.epoch());
        match hit {
            crate::quality::cache::CacheLookup::Hit(probe) => {
                assert_ne!(probe.measured_at, cached_at, "完成后刷新缓存");
                assert_eq!(probe.measured_at, sample.measured_at);
            }
            _ => panic!("bypass 完成后应刷新缓存"),
        }
        assert_eq!(report.disposition, TaskDisposition::Done);
        let result = fixture
            .state
            .quality_store
            .get("sync:s1:k1")
            .expect("查询结果")
            .expect("结果已写入");
        assert_eq!(result.action, "admitted");
        assert!(!result.cached);
        assert_eq!(result.measured_at, sample.measured_at);
        let ledger = fixture
            .state
            .task_store
            .ledger_get("s1", "inc", &fingerprint)
            .expect("查询账本")
            .expect("刷新账本");
        assert_eq!(ledger.status, LedgerStatus::Admitted);
        assert!(ledger.checked_at >= fixture.now);
    }

    #[tokio::test]
    async fn single_flight_waiter_is_real_sample_with_shared_probe_group() {
        // 同任务两个同 key 新候选：leader 真实探测，等待者共享真实测量。
        {
            let fixture = ProbeFixture::new_cached(2);
            fixture.seed_source_state();
            let rows = fixture.seed_pending(&[
                fixture_pending(&fixture, "k1", "http://up/shared.m3u8"),
                fixture_pending(&fixture, "k2", "http://up/shared.m3u8"),
            ]);
            let items = fixture.work_items(&rows);
            let fingerprints: Vec<String> = items
                .iter()
                .map(|item| item.candidate_fingerprint.clone().expect("指纹"))
                .collect();
            let task = fixture.task();
            let mut fake = FakeProber::new();
            fake.delay_ms = 50;
            let fake = Arc::new(fake);
            let budget = fixture.budget(&task);
            let outcome = run_probe(&fixture, items, &task, budget, fake.clone()).await;
            assert_eq!(
                fake.calls.load(Ordering::SeqCst),
                1,
                "同 key 只真实探测一次"
            );
            assert_eq!(outcome.samples.len(), 2);
            assert!(outcome
                .samples
                .iter()
                .all(|sample| sample.class == SampleClass::RealProbe));
            assert_eq!(
                outcome.samples[0].probe_group, outcome.samples[1].probe_group,
                "leader 与等待者共享 probe_group"
            );
            assert_eq!(
                outcome.samples[0].measured_at, outcome.samples[1].measured_at,
                "等待者复用同一真实测量时间"
            );
            for fingerprint in &fingerprints {
                let ledger = fixture
                    .state
                    .task_store
                    .ledger_get("s1", "inc", fingerprint)
                    .expect("查询账本")
                    .expect("等待者写自己的测量行");
                assert_eq!(ledger.status, LedgerStatus::Measured);
                assert_eq!(
                    ledger.checked_at, outcome.samples[0].measured_at,
                    "等待者测量行 checked_at 取共享真实测量时间"
                );
            }
            let report = crate::quality::commit::commit_single(
                &fixture.state,
                &task,
                &outcome.samples,
                outcome.stop,
                crate::schedule::now_epoch(),
            )
            .await;
            assert_eq!(report.disposition, TaskDisposition::Done);
            assert_eq!(report.stats.real_probes, 1, "等待者共享不增加真实探测数");
            for key in ["sync:s1:k1", "sync:s1:k2"] {
                let result = fixture
                    .state
                    .quality_store
                    .get(key)
                    .expect("查询结果")
                    .expect("结果已写入");
                assert_eq!(result.action, "admitted");
                assert!(!result.cached, "等待者仍是真实探测样本");
                assert_eq!(result.measured_at, outcome.samples[0].measured_at);
            }
        }
        // 等待者候选规则失败：仍按真实测量移出；guard tested 按 probe_group 去重。
        for guard_enabled in [false, true] {
            let fixture = ProbeFixture::new_with(2, move |config| {
                config.quality.probe_cache_enabled = true;
                config.quality.probe_cache_ttl_secs = 120;
                config.quality.probe_cache_max_entries = 2048;
                config.quality.probe_mode = "speed".into();
                if guard_enabled {
                    config.quality.guard_enabled = true;
                    config.quality.max_remove_ratio = 0.75;
                    config.quality.min_remove_count = 1;
                }
                config.groups.push(Group {
                    id: "g1".into(),
                    name: "宽松组".into(),
                    origin: "sync".into(),
                    source_id: "s1".into(),
                    source_group: "宽松组".into(),
                    quality: Some(QualityOverride {
                        min_speed_mib: Some(1.0),
                        ..QualityOverride::default()
                    }),
                    channels: vec![Channel {
                        id: "c1".into(),
                        name: "频道一".into(),
                        url: "http://up/old1.m3u8".into(),
                        source_id: "s1".into(),
                        source_key: "old1".into(),
                        sync_follow: true,
                        ..Channel::default()
                    }],
                    ..Group::default()
                });
                config.groups.push(Group {
                    id: "g2".into(),
                    name: "严格组".into(),
                    origin: "sync".into(),
                    source_id: "s1".into(),
                    source_group: "严格组".into(),
                    quality: Some(QualityOverride {
                        min_speed_mib: Some(10.0),
                        ..QualityOverride::default()
                    }),
                    channels: vec![Channel {
                        id: "c2".into(),
                        name: "频道二".into(),
                        url: "http://up/old2.m3u8".into(),
                        source_id: "s1".into(),
                        source_key: "old2".into(),
                        sync_follow: true,
                        ..Channel::default()
                    }],
                    ..Group::default()
                });
            });
            fixture.seed_source_state();
            let rows = fixture.seed_pending(&[
                url_change_pending(
                    &fixture,
                    "new1",
                    "http://up/new.m3u8",
                    "新组",
                    "g1",
                    "c1",
                    "old1",
                    "http://up/old1.m3u8",
                ),
                url_change_pending(
                    &fixture,
                    "new2",
                    "http://up/new.m3u8",
                    "新组",
                    "g2",
                    "c2",
                    "old2",
                    "http://up/old2.m3u8",
                ),
            ]);
            let items = fixture.work_items(&rows);
            let task = fixture.task();
            let mut fake = FakeProber::new();
            fake.delay_ms = 50;
            fake.speed_mib = 4.0;
            let fake = Arc::new(fake);
            let (outcome, report) =
                run_probe_and_commit(&fixture, items, &task, fake.clone()).await;
            assert_eq!(fake.calls.load(Ordering::SeqCst), 1);
            assert_eq!(outcome.samples.len(), 2);
            assert_eq!(
                outcome.samples[0].probe_group, outcome.samples[1].probe_group,
                "失败等待者仍共享 probe_group"
            );
            assert_eq!(outcome.samples[0].outcome, SampleOutcome::Pass);
            assert_eq!(outcome.samples[1].outcome, SampleOutcome::Fail);
            assert_eq!(report.stats.real_probes, 1);
            let result = fixture
                .state
                .quality_store
                .get("sync:s1:new2")
                .expect("查询结果")
                .expect("等待者结果");
            if guard_enabled {
                assert_eq!(
                    result.action, "removal_paused",
                    "guard tested 按 probe_group 只计 1 次，失败等待者触发 guard"
                );
                assert!(
                    fixture
                        .state
                        .snapshot()
                        .groups
                        .iter()
                        .flat_map(|group| group.channels.iter())
                        .any(|channel| channel.id == "c2"),
                    "guard 触发时不得移出"
                );
            } else {
                assert_eq!(result.action, "removed", "失败等待者按真实测量移出");
                assert!(!fixture
                    .state
                    .snapshot()
                    .groups
                    .iter()
                    .flat_map(|group| group.channels.iter())
                    .any(|channel| channel.id == "c2"));
            }
        }
    }

    #[tokio::test]
    async fn ffprobe_skipped_measurement_is_not_reused_from_cache_or_ledger() {
        let fixture = ProbeFixture::new_cached(1);
        fixture.seed_source_state();
        let rows = fixture.seed_pending(&[fixture_pending(&fixture, "k1", "http://up/1.m3u8")]);
        let items = fixture.work_items(&rows);
        let fingerprint = items[0].candidate_fingerprint.clone().expect("指纹");
        let task = fixture.task();
        let mut skipped = FakeProber::new();
        skipped.ffprobe_skipped = true;
        let skipped = Arc::new(skipped);
        let budget = fixture.budget(&task);
        let outcome = run_probe(&fixture, items.clone(), &task, budget, skipped.clone()).await;
        assert_eq!(skipped.calls.load(Ordering::SeqCst), 1);
        assert_eq!(outcome.samples.len(), 1);
        assert_eq!(outcome.samples[0].class, SampleClass::RealProbe);
        let ledger = fixture
            .state
            .task_store
            .ledger_get("s1", "inc", &fingerprint)
            .expect("查询账本")
            .expect("测量行");
        assert_eq!(ledger.status, LedgerStatus::Measured);
        let stored: StoredMeasurement =
            serde_json::from_str(&ledger.measurement).expect("解析测量");
        assert!(!stored.complete, "ffprobe 跳过必须标记不完整");
        assert_eq!(
            fixture.state.probe_cache.stats().entries,
            0,
            "不完整测量不得入缓存"
        );

        // 不完整 measured 行不得作为账本复用。
        let budget = fixture.budget(&task);
        let fake = Arc::new(FakeProber::new());
        let outcome = run_probe(&fixture, items.clone(), &task, budget, fake.clone()).await;
        assert_eq!(fake.calls.load(Ordering::SeqCst), 1, "不完整测量不得复用");
        assert_eq!(outcome.samples[0].class, SampleClass::RealProbe);

        // 不完整 admitted verdict 同样不得复用。
        fixture.state.probe_cache.clear_and_bump_epoch();
        fixture.put_ledger(&LedgerRow {
            source_id: "s1".into(),
            incarnation: "inc".into(),
            candidate_fingerprint: fingerprint.clone(),
            source_key: "k1".into(),
            url_hash: items[0].candidate.url_hash.clone(),
            rule_hash: rule_hash(
                &items[0].candidate.rules,
                &ProbeSignature::from_config(&fixture.state.snapshot(), false),
            ),
            probe_fingerprint: probe_fingerprint(&ProbeSignature::from_config(
                &fixture.state.snapshot(),
                false,
            )),
            status: LedgerStatus::Admitted,
            attempts: 0,
            checked_at: fixture.now,
            next_check_at: fixture.now + 6 * 3_600,
            measurement: serde_json::to_string(&stored).expect("序列化测量"),
        });
        let budget = fixture.budget(&task);
        let fake = Arc::new(FakeProber::new());
        let outcome = run_probe(&fixture, items, &task, budget, fake.clone()).await;
        assert_eq!(
            fake.calls.load(Ordering::SeqCst),
            1,
            "不完整 verdict 不得复用"
        );
        assert_eq!(outcome.samples[0].class, SampleClass::RealProbe);
    }

    /// 提供媒体清单与 TS 切片，供真实探测走完整 HLS 采样流程。
    async fn serve_hls_for_real_probe() -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 1024];
                    let read = socket.read(&mut buf).await.unwrap_or(0);
                    let request = String::from_utf8_lossy(&buf[..read]);
                    let (mime, payload): (&str, Vec<u8>) = if request.starts_with("GET /live.m3u8 ")
                    {
                        (
                            "application/vnd.apple.mpegurl",
                            b"#EXTM3U\n#EXTINF:1,\nseg1\n#EXTINF:1,\nseg2\n".to_vec(),
                        )
                    } else {
                        let mut segment = vec![0u8; 512];
                        segment[0] = 0x47;
                        segment[188] = 0x47;
                        segment[376] = 0x47;
                        ("video/mp2t", segment)
                    };
                    let header = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: {mime}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        payload.len()
                    );
                    let _ = socket.write_all(header.as_bytes()).await;
                    let _ = socket.write_all(&payload).await;
                });
            }
        });
        format!("http://{addr}/live.m3u8")
    }

    /// ffprobe 识别失败时测量不完整：不入缓存、不作账本复用，下次重新探测。
    #[tokio::test]
    async fn real_probe_ffprobe_error_is_incomplete_and_reprobed() {
        let fixture = ProbeFixture::new_with(1, |config| {
            config.quality.probe_cache_enabled = true;
            config.quality.probe_cache_ttl_secs = 120;
            config.quality.probe_cache_max_entries = 2048;
            config.quality.probe_mode = "full".into();
            config.quality.ffprobe = true;
            config.quality.ffprobe_min_speed_mib = 0.0;
            config.quality.rules.min_resolution = "1280x720".into();
            config.quality.rules.fallback_speed_mib = 0.000001;
        });
        let tools = fixture.dir.join("tools");
        std::fs::create_dir_all(&tools).expect("建工具目录");
        let marker = fixture.dir.join("ffprobe-runs");
        let script = tools.join("ffprobe");
        let body = format!(
            "#!/bin/sh\nif [ \"$1\" = \"-version\" ]; then\n  echo 'ffprobe version 6.0'\n  exit 0\nfi\nprintf 'run\\n' >> '{}'\ncat > /dev/null\necho 'bad input' >&2\nexit 1\n",
            marker.display()
        );
        std::fs::write(&script, body).expect("写 ffprobe 脚本");
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
                .expect("设置权限");
        }
        let url = serve_hls_for_real_probe().await;
        fixture.seed_source_state();
        let rows = fixture.seed_pending(&[fixture_pending(&fixture, "k1", &url)]);
        let items = fixture.work_items(&rows);
        let fingerprint = items[0].candidate_fingerprint.clone().expect("指纹");
        let task = fixture.task();
        let prober: Arc<dyn Prober> = Arc::new(RealProber);

        let budget = fixture.budget(&task);
        let outcome = tokio::time::timeout(
            Duration::from_secs(10),
            probe_task(
                &fixture.state,
                &task,
                items.clone(),
                prober.clone(),
                fixture.state.probe_runtime.clone(),
                budget,
                fixture.now,
            ),
        )
        .await
        .expect("首次 probe_task 超时");
        assert_eq!(outcome.samples.len(), 1);
        assert_eq!(outcome.samples[0].class, SampleClass::RealProbe);
        assert_eq!(
            outcome.samples[0].outcome,
            SampleOutcome::Pass,
            "分辨率未知仍按兜底速率判定通过"
        );
        let ledger = fixture
            .state
            .task_store
            .ledger_get("s1", "inc", &fingerprint)
            .expect("查询账本")
            .expect("测量行");
        assert_eq!(ledger.status, LedgerStatus::Measured);
        let stored: StoredMeasurement =
            serde_json::from_str(&ledger.measurement).expect("解析测量");
        assert!(
            !stored.probe_error,
            "ffprobe 失败不得把探测标为 probe_error"
        );
        assert_eq!(stored.width, None);
        assert_eq!(stored.height, None);
        assert!(!stored.complete, "ffprobe 识别失败必须标记测量不完整");
        assert_eq!(
            fixture.state.probe_cache.stats().entries,
            0,
            "不完整测量不得入 ProbeCache"
        );
        assert_eq!(
            std::fs::read_to_string(&marker)
                .unwrap_or_default()
                .lines()
                .count(),
            1,
            "首轮应调用一次 ffprobe"
        );

        let budget = fixture.budget(&task);
        let outcome = tokio::time::timeout(
            Duration::from_secs(10),
            probe_task(
                &fixture.state,
                &task,
                items,
                prober,
                fixture.state.probe_runtime.clone(),
                budget,
                fixture.now,
            ),
        )
        .await
        .expect("再次 probe_task 超时");
        assert_eq!(outcome.samples.len(), 1);
        assert_eq!(
            outcome.samples[0].class,
            SampleClass::RealProbe,
            "不完整测量不得作为账本复用，必须重新真实探测"
        );
        assert_eq!(
            fixture.state.probe_cache.stats().entries,
            0,
            "重新探测后不完整测量仍不得入缓存"
        );
        assert_eq!(
            std::fs::read_to_string(&marker)
                .unwrap_or_default()
                .lines()
                .count(),
            2,
            "下一轮必须重新运行 ffprobe"
        );
    }

    fn host_fixture(concurrency: u32, min_speed_mib: f64) -> ProbeFixture {
        ProbeFixture::new_with(concurrency, move |config| {
            config.quality.probe_cache_enabled = true;
            config.quality.probe_cache_ttl_secs = 120;
            config.quality.probe_cache_max_entries = 2048;
            config.quality.probe_mode = "speed".into();
            config.quality.rules.host_cache = true;
            config.quality.rules.min_speed_mib = min_speed_mib;
        })
    }

    fn host_group(
        id: &str,
        name: &str,
        min_speed_mib: f64,
        channels: Vec<crate::config::model::Channel>,
    ) -> crate::config::model::Group {
        let mut group = crate::config::model::Group {
            id: id.into(),
            name: name.into(),
            origin: "sync".into(),
            source_id: "s1".into(),
            source_group: name.into(),
            quality: Some(crate::config::model::QualityOverride {
                host_cache: Some(true),
                min_speed_mib: Some(min_speed_mib),
                ..crate::config::model::QualityOverride::default()
            }),
            channels,
            ..crate::config::model::Group::default()
        };
        group.extra.insert(
            "sync_target".into(),
            serde_json::json!(format!("group:{name}")),
        );
        group
    }

    fn host_channel(id: &str, key: &str, url: &str) -> crate::config::model::Channel {
        crate::config::model::Channel {
            id: id.into(),
            name: format!("频道{id}"),
            url: url.into(),
            source_id: "s1".into(),
            source_key: key.into(),
            sync_follow: true,
            ..crate::config::model::Channel::default()
        }
    }

    #[tokio::test]
    async fn host_reuse_is_marked_cached_and_not_shared_between_workers() {
        // 同一任务内同 Host 两个候选：第一个直接探测，第二个合并 Host 速率/延迟。
        let fixture = host_fixture(1, 0.0);
        fixture.seed_source_state();
        let rows = fixture.seed_pending(&[
            fixture_pending(&fixture, "k1", "http://up/one.m3u8"),
            fixture_pending(&fixture, "k2", "http://up/two.m3u8"),
        ]);
        let items = fixture.work_items(&rows);
        let mut fake = FakeProber::new();
        fake.speed_by_call = Some(vec![4.0, 9.0]);
        fake.delay_by_call = Some(vec![30, 90]);
        let fake = Arc::new(fake);
        let task = fixture.task();
        let fingerprint_k2 = items[1].candidate_fingerprint.clone().expect("指纹");
        let (outcome, report) = run_probe_and_commit(&fixture, items, &task, fake.clone()).await;

        assert_eq!(
            fake.calls.load(Ordering::SeqCst),
            2,
            "首候选直接探测，次候选只做 Host 轻探测"
        );
        assert_eq!(outcome.samples.len(), 2);
        let direct = &outcome.samples[0];
        let reused = &outcome.samples[1];
        assert_eq!(direct.class, SampleClass::RealProbe);
        assert_eq!(reused.class, SampleClass::HostReuse);
        assert_eq!(
            reused.measured_at, direct.measured_at,
            "Host 复用 measured_at 取 Host 原测量时间"
        );
        let stored = reused.measurement.as_ref().expect("复用样本测量");
        assert_eq!(stored.speed_mib, Some(4.0), "速率取 Host 原测量值");
        assert_eq!(stored.delay_ms, Some(30), "延迟取 Host 原测量值");
        assert_eq!(report.disposition, TaskDisposition::Done);
        assert_eq!(report.stats.host_reused, 1);
        assert_eq!(report.stats.real_probes, 1);
        assert_eq!(report.stats.cache_reused, 0);

        let result = fixture
            .state
            .quality_store
            .get("sync:s1:k2")
            .expect("查询结果")
            .expect("结果已写入");
        assert_eq!(result.action, "admitted");
        assert!(result.cached, "Host 复用结果必须标记 cached");
        assert_eq!(result.measured_at, direct.measured_at);
        assert_eq!(result.next_check_at, direct.measured_at + 6 * 3_600);
        assert_eq!(result.speed_kib, Some(4_096));
        assert_eq!(result.delay_ms, Some(30));
        assert!(
            fixture
                .state
                .task_store
                .ledger_get("s1", "inc", &fingerprint_k2)
                .expect("查询账本")
                .is_none(),
            "Host 复用不写账本"
        );

        // 两个不同任务的 RunMemo 不共享 Host 条目。
        let isolated = host_fixture(1, 0.0);
        isolated.seed_source_state();
        let rows = isolated.seed_pending(&[
            fixture_pending(&isolated, "k1", "http://up/one.m3u8"),
            fixture_pending(&isolated, "k2", "http://up/two.m3u8"),
        ]);
        let items = isolated.work_items(&rows);
        let mut fake = FakeProber::new();
        fake.speed_by_call = Some(vec![4.0, 9.0]);
        fake.delay_by_call = Some(vec![30, 90]);
        let fake = Arc::new(fake);
        let task_one = isolated.task();
        let budget = isolated.budget(&task_one);
        let first = run_probe(
            &isolated,
            vec![items[0].clone()],
            &task_one,
            budget,
            fake.clone(),
        )
        .await;
        assert_eq!(first.samples[0].class, SampleClass::RealProbe);
        let task_two = isolated.task();
        let budget = isolated.budget(&task_two);
        let second = run_probe(
            &isolated,
            vec![items[1].clone()],
            &task_two,
            budget,
            fake.clone(),
        )
        .await;
        assert_eq!(fake.calls.load(Ordering::SeqCst), 2);
        assert_eq!(
            second.samples[0].class,
            SampleClass::RealProbe,
            "新任务不得复用旧任务 RunMemo 的 Host 条目"
        );
        let fingerprint_k2 = items[1].candidate_fingerprint.clone().expect("指纹");
        let ledger = isolated
            .state
            .task_store
            .ledger_get("s1", "inc", &fingerprint_k2)
            .expect("查询账本")
            .expect("测量行");
        let stored: StoredMeasurement =
            serde_json::from_str(&ledger.measurement).expect("解析测量");
        assert_eq!(stored.speed_mib, Some(9.0), "跨任务候选必须重新直接探测");
    }

    #[tokio::test]
    async fn host_reuse_not_inserted_into_probe_cache_or_single_flight() {
        let fixture = host_fixture(2, 0.0);
        fixture.seed_source_state();
        let rows = fixture.seed_pending(&[
            fixture_pending(&fixture, "k1", "http://up/shared.m3u8"),
            fixture_pending(&fixture, "k2", "http://up/shared.m3u8"),
            fixture_pending(&fixture, "k3", "http://up/third.m3u8"),
        ]);
        let items = fixture.work_items(&rows);
        let (key_shared, required_shared, _) = prepared_flight(&fixture, &items[0]).await;
        let (key_third, _, _) = prepared_flight(&fixture, &items[2]).await;
        let fingerprint_k3 = items[2].candidate_fingerprint.clone().expect("指纹");
        let mut fake = FakeProber::new();
        fake.delay_ms = 50;
        fake.speed_by_call = Some(vec![4.0, 9.0]);
        fake.delay_by_call = Some(vec![30, 90]);
        let fake = Arc::new(fake);
        let task = fixture.task();
        let (outcome, report) = run_probe_and_commit(&fixture, items, &task, fake.clone()).await;

        assert_eq!(
            fake.calls.load(Ordering::SeqCst),
            2,
            "leader 直接探测一次，Host 复用仅轻探测一次；等待者不调用 Prober"
        );
        assert_eq!(outcome.samples.len(), 3);
        assert_eq!(outcome.samples[0].class, SampleClass::RealProbe);
        assert_eq!(
            outcome.samples[1].class,
            SampleClass::RealProbe,
            "等待者拿到 direct 结果"
        );
        assert_eq!(outcome.samples[2].class, SampleClass::HostReuse);
        assert_eq!(
            outcome.samples[1].measured_at, outcome.samples[0].measured_at,
            "等待者共享直接探测时间"
        );
        assert_eq!(
            outcome.samples[2].measured_at, outcome.samples[0].measured_at,
            "Host 复用取 Host 原测量时间"
        );
        let host_stored = outcome.samples[2]
            .measurement
            .as_ref()
            .expect("Host 复用测量");
        assert_eq!(host_stored.speed_mib, Some(4.0));
        assert_eq!(host_stored.delay_ms, Some(30));

        let stats = fixture.state.probe_cache.stats();
        assert_eq!(stats.entries, 1, "只有 direct 结果进入 ProbeCache");
        assert_eq!(stats.hits, 0);
        assert_eq!(stats.misses, 3);
        assert_eq!(stats.single_flight_merged, 1);
        let epoch = fixture.state.probe_cache.epoch();
        let now = Instant::now();
        match fixture.state.probe_cache.get(&key_shared, now, epoch) {
            cache::CacheLookup::Hit(probe) => {
                assert_eq!(
                    probe.measurement.speed_mib,
                    Some(4.0),
                    "缓存值为 direct 结果"
                );
                assert_eq!(probe.measurement.delay_ms, Some(30));
                assert_eq!(probe.measured_at, outcome.samples[0].measured_at);
                assert_eq!(probe.mode, probe::ProbeMode::Speed);
            }
            _ => panic!("leader 直接探测结果应写入缓存"),
        }
        assert!(
            matches!(
                fixture.state.probe_cache.get(&key_third, now, epoch),
                cache::CacheLookup::Miss
            ),
            "Host 合并后的测量不得写入 ProbeCache"
        );
        assert_eq!(
            fixture.state.probe_cache.stats().entries,
            1,
            "Host 复用不增加缓存条目"
        );
        // 等待者所需能力位与 leader 一致，不因 Host 复用降低。
        assert_eq!(
            required_shared,
            Capabilities::required(probe::ProbeMode::Speed, false)
        );

        assert_eq!(report.disposition, TaskDisposition::Done);
        assert_eq!(report.stats.real_probes, 1, "等待者共享同一真实探测");
        assert_eq!(report.stats.host_reused, 1);
        assert_eq!(report.stats.cache_reused, 0);
        for (key, cached) in [
            ("sync:s1:k1", false),
            ("sync:s1:k2", false),
            ("sync:s1:k3", true),
        ] {
            let result = fixture
                .state
                .quality_store
                .get(key)
                .expect("查询结果")
                .expect("结果已写入");
            assert_eq!(result.action, "admitted");
            assert_eq!(result.cached, cached, "{key} cached 标记");
            assert_eq!(result.measured_at, outcome.samples[0].measured_at);
        }
        let result_k3 = fixture
            .state
            .quality_store
            .get("sync:s1:k3")
            .expect("查询结果")
            .expect("结果已写入");
        assert_eq!(result_k3.next_check_at, result_k3.measured_at + 6 * 3_600);
        assert!(
            fixture
                .state
                .task_store
                .ledger_get("s1", "inc", &fingerprint_k3)
                .expect("查询账本")
                .is_none(),
            "Host 复用不写账本"
        );
    }

    #[tokio::test]
    async fn host_reuse_failed_verdict_triggers_real_probe() {
        for (index, real_speed) in [4.0_f64, 6.0].into_iter().enumerate() {
            let fixture = ProbeFixture::new_with(1, move |config| {
                config.quality.probe_cache_enabled = true;
                config.quality.probe_cache_ttl_secs = 120;
                config.quality.probe_cache_max_entries = 2048;
                config.quality.probe_mode = "speed".into();
                config.quality.rules.host_cache = false;
                config.quality.guard_enabled = true;
                config.quality.max_remove_ratio = 0.5;
                config.quality.min_remove_count = 2;
                config.groups.push(host_group(
                    "g1",
                    "宽松组",
                    2.0,
                    vec![host_channel("c1", "old1", "http://up/old1.m3u8")],
                ));
                config.groups.push(host_group(
                    "g2",
                    "严格组",
                    5.0,
                    vec![host_channel("c2", "old2", "http://up/old2.m3u8")],
                ));
            });
            fixture.seed_source_state();
            let rows = fixture.seed_pending(&[
                url_change_pending(
                    &fixture,
                    "new1",
                    "http://up/a.m3u8",
                    "宽松组",
                    "g1",
                    "c1",
                    "old1",
                    "http://up/old1.m3u8",
                ),
                url_change_pending(
                    &fixture,
                    "new2",
                    "http://up/b.m3u8",
                    "严格组",
                    "g2",
                    "c2",
                    "old2",
                    "http://up/old2.m3u8",
                ),
            ]);
            let items = fixture.work_items(&rows);
            assert!(items[0].candidate.rules.host_cache);
            assert_eq!(items[0].candidate.rules.min_speed_mib, 2.0);
            assert_eq!(items[1].candidate.rules.min_speed_mib, 5.0);
            let mut fake = FakeProber::new();
            fake.speed_by_call = Some(vec![4.0, 9.0, real_speed]);
            fake.delay_by_call = Some(vec![30, 90, 40]);
            let fake = Arc::new(fake);
            let task = fixture.task();
            let (outcome, report) =
                run_probe_and_commit(&fixture, items, &task, fake.clone()).await;

            assert_eq!(
                fake.calls.load(Ordering::SeqCst),
                3,
                "case {index}: Host 合并失败后必须真实探测"
            );
            assert_eq!(outcome.samples.len(), 2);
            assert_eq!(outcome.samples[0].class, SampleClass::RealProbe);
            assert_eq!(outcome.samples[1].class, SampleClass::RealProbe);
            assert_eq!(outcome.samples[0].outcome, SampleOutcome::Pass);
            assert_eq!(report.stats.host_reused, 0, "失败的 Host 合并不计复用样本");
            assert_eq!(report.stats.real_probes, 2);
            let result = fixture
                .state
                .quality_store
                .get("sync:s1:new2")
                .expect("查询结果")
                .expect("结果已写入");
            if real_speed >= 5.0 {
                assert_eq!(outcome.samples[1].outcome, SampleOutcome::Pass);
                assert_eq!(result.action, "admitted", "真实探测通过才准入");
                assert!(!result.cached, "真实探测结果不得标记 cached");
            } else {
                assert_eq!(outcome.samples[1].outcome, SampleOutcome::Fail);
                assert_eq!(result.action, "removed", "只有真实探测失败才可移除");
                assert!(!result.cached);
                assert!(
                    fixture
                        .state
                        .snapshot()
                        .groups
                        .iter()
                        .flat_map(|group| group.channels.iter())
                        .all(|channel| channel.id != "c2"),
                    "真实探测失败后旧频道移出"
                );
            }
        }
    }

    #[tokio::test]
    async fn host_reuse_pass_not_counted_in_guard() {
        for guard_enabled in [false, true] {
            let fixture = ProbeFixture::new_with(1, move |config| {
                config.quality.probe_cache_enabled = true;
                config.quality.probe_cache_ttl_secs = 120;
                config.quality.probe_cache_max_entries = 2048;
                config.quality.probe_mode = "speed".into();
                config.quality.rules.host_cache = false;
                config.quality.guard_enabled = guard_enabled;
                config.quality.max_remove_ratio = 0.5;
                config.quality.min_remove_count = 1;
                config.groups.push(host_group(
                    "g1",
                    "体育",
                    2.0,
                    vec![
                        host_channel("c1", "old1", "http://up/old1.m3u8"),
                        host_channel("c2", "old2", "http://up/old2.m3u8"),
                        host_channel("c3", "old3", "http://other/old3.m3u8"),
                    ],
                ));
            });
            fixture.seed_source_state();
            let rows = fixture.seed_pending(&[
                url_change_pending(
                    &fixture,
                    "new1",
                    "http://up/a.m3u8",
                    "体育",
                    "g1",
                    "c1",
                    "old1",
                    "http://up/old1.m3u8",
                ),
                url_change_pending(
                    &fixture,
                    "new2",
                    "http://up/b.m3u8",
                    "体育",
                    "g1",
                    "c2",
                    "old2",
                    "http://up/old2.m3u8",
                ),
                url_change_pending(
                    &fixture,
                    "new3",
                    "http://other/c.m3u8",
                    "体育",
                    "g1",
                    "c3",
                    "old3",
                    "http://other/old3.m3u8",
                ),
            ]);
            let items = fixture.work_items(&rows);
            let mut fake = FakeProber::new();
            fake.speed_by_call = Some(vec![4.0, 9.0, 1.0]);
            fake.delay_by_call = Some(vec![30, 90, 25]);
            let fake = Arc::new(fake);
            let task = fixture.task();
            let (outcome, report) =
                run_probe_and_commit(&fixture, items, &task, fake.clone()).await;

            assert_eq!(fake.calls.load(Ordering::SeqCst), 3);
            assert_eq!(outcome.samples.len(), 3);
            assert_eq!(outcome.samples[0].class, SampleClass::RealProbe);
            assert_eq!(outcome.samples[1].class, SampleClass::HostReuse);
            assert_eq!(outcome.samples[2].class, SampleClass::RealProbe);
            assert_eq!(
                outcome.samples[1].measured_at,
                outcome.samples[0].measured_at
            );
            let host_stored = outcome.samples[1].measurement.as_ref().expect("Host 测量");
            assert_eq!(host_stored.speed_mib, Some(4.0));
            assert_eq!(host_stored.delay_ms, Some(30));
            assert_eq!(report.stats.host_reused, 1);
            assert_eq!(report.stats.real_probes, 2);
            let reuse = fixture
                .state
                .quality_store
                .get("sync:s1:new2")
                .expect("查询结果")
                .expect("复用结果");
            if guard_enabled {
                assert_eq!(reuse.action, "held", "guard 触发时通过样本也暂停");
            } else {
                assert_eq!(reuse.action, "admitted");
                assert_eq!(
                    reuse.next_check_at,
                    outcome.samples[0].measured_at + 6 * 3_600
                );
            }
            assert!(reuse.cached);
            assert_eq!(reuse.measured_at, outcome.samples[0].measured_at);
            let failed = fixture
                .state
                .quality_store
                .get("sync:s1:new3")
                .expect("查询结果")
                .expect("失败结果");
            if guard_enabled {
                assert_eq!(
                    failed.action, "removal_paused",
                    "guard.tested 只计真实探测：2 个真实样本中 1 个失败达到 0.5 比例"
                );
                assert!(
                    fixture
                        .state
                        .snapshot()
                        .groups
                        .iter()
                        .flat_map(|group| group.channels.iter())
                        .any(|channel| channel.id == "c3"),
                    "guard 触发不移出"
                );
            } else {
                assert_eq!(failed.action, "removed", "真实失败才移出");
                assert!(fixture
                    .state
                    .snapshot()
                    .groups
                    .iter()
                    .flat_map(|group| group.channels.iter())
                    .all(|channel| channel.id != "c3"));
            }
        }
    }

    #[tokio::test]
    async fn bypass_cache_still_applies_host_merge() {
        let fixture = host_fixture(1, 0.0);
        fixture.seed_source_state();
        let rows = fixture.seed_pending(&[
            fixture_pending(&fixture, "k1", "http://up/one.m3u8"),
            fixture_pending(&fixture, "k2", "http://up/two.m3u8"),
        ]);
        let items = fixture.work_items(&rows);
        let (key_k2, _, _) = prepared_flight(&fixture, &items[1]).await;
        let fingerprint_k2 = items[1].candidate_fingerprint.clone().expect("指纹");
        let mut fake = FakeProber::new();
        fake.speed_by_call = Some(vec![4.0, 9.0]);
        fake.delay_by_call = Some(vec![30, 90]);
        let fake = Arc::new(fake);
        let mut task = fixture.task();
        task.bypass_cache = true;
        let (outcome, report) = run_probe_and_commit(&fixture, items, &task, fake.clone()).await;

        assert_eq!(
            fake.calls.load(Ordering::SeqCst),
            2,
            "bypass 下首候选直接探测，次候选只做 Host 轻探测"
        );
        assert_eq!(outcome.samples.len(), 2);
        assert_eq!(outcome.samples[0].class, SampleClass::RealProbe);
        assert_eq!(outcome.samples[1].class, SampleClass::HostReuse);
        assert_eq!(
            outcome.samples[1].measured_at, outcome.samples[0].measured_at,
            "bypass 下 Host 复用仍取 Host 原测量时间"
        );
        let stored = outcome.samples[1].measurement.as_ref().expect("Host 测量");
        assert_eq!(stored.speed_mib, Some(4.0));
        assert_eq!(stored.delay_ms, Some(30));

        let stats = fixture.state.probe_cache.stats();
        assert_eq!(stats.bypassed, 2, "bypass 候选都统计绕过");
        assert_eq!(stats.hits, 0, "bypass 不读取 ProbeCache");
        assert_eq!(stats.misses, 0, "bypass 不做缓存未命中查询");
        assert_eq!(
            stats.single_flight_merged, 0,
            "bypass 不加入 single-flight 等待"
        );
        assert_eq!(stats.entries, 1, "只有直接探测结果刷新缓存");
        assert!(
            matches!(
                fixture.state.probe_cache.get(
                    &key_k2,
                    Instant::now(),
                    fixture.state.probe_cache.epoch()
                ),
                cache::CacheLookup::Miss
            ),
            "Host 合并结果不得写入 ProbeCache"
        );

        assert_eq!(report.disposition, TaskDisposition::Done);
        assert_eq!(report.stats.host_reused, 1);
        assert_eq!(report.stats.real_probes, 1);
        assert_eq!(report.stats.cache_reused, 0);
        let result = fixture
            .state
            .quality_store
            .get("sync:s1:k2")
            .expect("查询结果")
            .expect("结果已写入");
        assert_eq!(result.action, "admitted");
        assert!(result.cached);
        assert_eq!(result.measured_at, outcome.samples[0].measured_at);
        assert_eq!(
            result.next_check_at,
            outcome.samples[0].measured_at + 6 * 3_600
        );
        assert!(
            fixture
                .state
                .task_store
                .ledger_get("s1", "inc", &fingerprint_k2)
                .expect("查询账本")
                .is_none(),
            "Host 复用不写账本"
        );

        // 关闭 ProbeCache 时 bypass 同样不关闭 Host 合并。
        let fixture = ProbeFixture::new_with(1, |config| {
            config.quality.probe_cache_enabled = false;
            config.quality.probe_mode = "speed".into();
            config.quality.rules.host_cache = true;
        });
        fixture.seed_source_state();
        let rows = fixture.seed_pending(&[
            fixture_pending(&fixture, "k1", "http://up/one.m3u8"),
            fixture_pending(&fixture, "k2", "http://up/two.m3u8"),
        ]);
        let items = fixture.work_items(&rows);
        let mut fake = FakeProber::new();
        fake.speed_by_call = Some(vec![4.0, 9.0]);
        fake.delay_by_call = Some(vec![30, 90]);
        let fake = Arc::new(fake);
        let mut task = fixture.task();
        task.bypass_cache = true;
        let (outcome, report) = run_probe_and_commit(&fixture, items, &task, fake.clone()).await;
        assert_eq!(
            fake.calls.load(Ordering::SeqCst),
            2,
            "关闭缓存时 bypass 候选仍执行 Host 复用轻探测"
        );
        assert_eq!(outcome.samples.len(), 2);
        assert_eq!(outcome.samples[0].class, SampleClass::RealProbe);
        assert_eq!(outcome.samples[1].class, SampleClass::HostReuse);
        assert_eq!(
            outcome.samples[1].measured_at,
            outcome.samples[0].measured_at
        );
        let stored = outcome.samples[1].measurement.as_ref().expect("Host 测量");
        assert_eq!(stored.speed_mib, Some(4.0));
        assert_eq!(stored.delay_ms, Some(30));
        assert_eq!(report.stats.host_reused, 1);
        assert_eq!(report.stats.real_probes, 1);
        let result = fixture
            .state
            .quality_store
            .get("sync:s1:k2")
            .expect("查询结果")
            .expect("结果已写入");
        assert_eq!(result.action, "admitted");
        assert!(result.cached);
    }

    #[tokio::test]
    async fn budget_cut_measurement_not_inserted_into_host_table() {
        // 预算截断的直接探测结果不得进入任务级 Host 表，后续候选必须真实探测。
        let fixture = host_fixture(1, 0.0);
        fixture.seed_source_state();
        let rows = fixture.seed_pending(&[
            fixture_pending(&fixture, "k1", "http://up/one.m3u8"),
            fixture_pending(&fixture, "k2", "http://up/two.m3u8"),
        ]);
        let items = fixture.work_items(&rows);
        let task = fixture.task();
        let ctx = ProbeContext::from_task(&task);
        let runtime = fixture.state.probe_runtime.clone();
        let budget = Arc::new(TaskGroupBudget {
            max_bytes: 1_024,
            ..TaskGroupBudget::from_config(
                &fixture.config,
                task.cancel.clone(),
                task.yield_requested.clone(),
            )
        });
        let memo = Arc::new(Mutex::new(RunMemo::default()));
        let mut fake = FakeProber::new();
        fake.bytes = 2_048;
        fake.speed_by_call = Some(vec![4.0, 9.0]);
        fake.delay_by_call = Some(vec![30, 90]);
        let fake = Arc::new(fake);
        let prober: Arc<dyn Prober> = fake.clone();
        let first = probe_batch_item(
            fixture.state.clone(),
            fixture.config.clone(),
            items[0].clone(),
            prober.clone(),
            runtime.clone(),
            budget.clone(),
            memo.clone(),
            ctx.clone(),
            0,
            fixture.now,
            0,
            0,
        )
        .await;
        let (first_result, first_stored) = match first {
            BatchItemResult::Probed { result, stored, .. } => (result, stored),
            _ => panic!("首候选应完成探测"),
        };
        assert_eq!(first_result.class, SampleClass::RealProbe);
        assert_eq!(first_result.outcome.measurement.speed_mib, Some(4.0));
        assert!(!first_stored.complete, "预算截断必须标记不完整");
        assert!(!first_result.cacheable);
        let host_key = gate::prepare_probe(
            &fixture.state,
            fixture.config.as_ref(),
            &items[0].candidate,
            resolve_upstream_for(&items[0]),
        )
        .await
        .host_key
        .expect("Host key");
        assert!(
            memo.lock().unwrap().host_entry(&host_key).is_none(),
            "预算截断的直接探测结果不得写入任务级 Host 表"
        );

        let second = probe_batch_item(
            fixture.state.clone(),
            fixture.config.clone(),
            items[1].clone(),
            prober,
            runtime,
            budget,
            memo.clone(),
            ctx,
            0,
            fixture.now,
            0,
            1,
        )
        .await;
        let second_result = match second {
            BatchItemResult::Probed { result, .. } => result,
            _ => panic!("次候选应完成探测"),
        };
        assert_eq!(
            second_result.class,
            SampleClass::RealProbe,
            "Host 表无条目时后续候选必须真实探测"
        );
        assert_eq!(
            second_result.outcome.measurement.speed_mib,
            Some(9.0),
            "使用第二次直接探测结果而非截断测量"
        );
        assert_eq!(second_result.outcome.measurement.delay_ms, Some(90));

        // 已有 Host 条目时轻探测触发预算截断：复用样本的 stored.complete 也必须为 false。
        let fixture = host_fixture(1, 0.0);
        fixture.seed_source_state();
        let rows = fixture.seed_pending(&[fixture_pending(&fixture, "k1", "http://up/one.m3u8")]);
        let items = fixture.work_items(&rows);
        let task = fixture.task();
        let ctx = ProbeContext::from_task(&task);
        let runtime = fixture.state.probe_runtime.clone();
        let budget = Arc::new(TaskGroupBudget {
            max_bytes: 1_024,
            ..TaskGroupBudget::from_config(
                &fixture.config,
                task.cancel.clone(),
                task.yield_requested.clone(),
            )
        });
        let memo = Arc::new(Mutex::new(RunMemo::default()));
        let prepared = gate::prepare_probe(
            &fixture.state,
            fixture.config.as_ref(),
            &items[0].candidate,
            resolve_upstream_for(&items[0]),
        )
        .await;
        let host_key = prepared.host_key.clone().expect("Host key");
        memo.lock().unwrap().insert_host(
            host_key,
            Measurement {
                reachable: true,
                speed_mib: Some(4.0),
                delay_ms: Some(30),
                ..Measurement::default()
            },
            fixture.now,
        );
        let mut fake = FakeProber::new();
        fake.bytes = 2_048;
        fake.speed_by_call = Some(vec![9.0]);
        fake.delay_by_call = Some(vec![90]);
        let fake = Arc::new(fake);
        let prober: Arc<dyn Prober> = fake.clone();
        let reused = probe_batch_item(
            fixture.state.clone(),
            fixture.config.clone(),
            items[0].clone(),
            prober,
            runtime,
            budget,
            memo,
            ctx,
            0,
            fixture.now,
            0,
            0,
        )
        .await;
        let (reused_result, reused_stored) = match reused {
            BatchItemResult::Probed { result, stored, .. } => (result, stored),
            _ => panic!("Host 复用应完成"),
        };
        assert_eq!(reused_result.class, SampleClass::HostReuse);
        assert!(reused_result.cached);
        assert_eq!(reused_result.outcome.measurement.speed_mib, Some(4.0));
        assert_eq!(reused_result.outcome.measurement.delay_ms, Some(30));
        assert!(
            !reused_stored.complete,
            "Host 复用轻探测触发预算截断时 stored.complete 必须为 false"
        );
    }
}

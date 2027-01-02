# 质量检测缓存与范围实施计划（第二阶段）

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 在队列核心之上加入进程级探测测量缓存、single-flight、Host 缓存修正、订阅源分组与源频道范围，以及对应的运行参数、统计与前端入口。

**Architecture:** `ProbeCache` 与 single-flight 在 worker 的探测入口生效，指纹与账本解耦。缓存只复用真实探测的完整测量，不写账本、不替代周期检测。Host 缓存改为在缓存/single-flight 结果之后按调用方规则合并，并标记为复用样本。`RunScope` 增加 `UpstreamGroup` 与 `SourceKey`，匹配同时覆盖物化频道与 pending 候选。

**Tech Stack:** 同第一份计划（Rust、tokio、axum、serde、React + TypeScript 自研组件）。不新增依赖。

**Spec:** `docs/superpowers/specs/2026-12-15-quality-task-queue-design.md`（§8.7、§10、§11、§13）。前置计划：`2026-12-16-quality-task-queue-core.md`。

## Global Constraints

- 不引入新 crate、UI 库、图标库、Tailwind。前端遵守 `AGENTS.md`：只用令牌，不写死颜色、圆角、高度、过渡时长，不用 `!important`。
- 缓存键使用带长度前缀的规范序列化 + SHA-256（域前缀 `quality-probe-cache:v1`）。不得使用 `DefaultHasher`。不得跨档复用（Full 不服务 Reachability/Playlist）。
- 不缓存 `probe_error`。不实现负缓存。`ffprobe_skipped` 或预算截断的不完整测量不入缓存、不作为账本复用依据。
- 缓存命中不写账本、不改 `first_fail_at`、不推进 `next_check_at`（结果用 `measured_at + interval` 计算）。缓存或 Host 复用样本不计入 guard 的 `tested`/`removals`。复用导致失败判定时必须真实探测。
- 缓存值与账本测量不保存完整 URL 与鉴权头。日志只输出不可逆 key。错误文本截断到 160 字符。
- 手动 `bypass_cache=true` 默认值保持。它跳过 ProbeCache 读取、账本复用与 single-flight 等待，并写缓存与账本。
- 缓存配置字段放 `[quality]`，不放进规则或覆盖结构。范围 120 秒（0–600）与 2048（16–16384）。
- 每个任务结束前运行 `cargo fmt --check`、`cargo clippy --all-targets`、`cargo test`。前端任务运行 `pnpm -C frontend build`。

## Review Focus

- **缓存失败判定**：缓存命中后按当前规则判定失败。期望：丢弃命中并真实探测。真实探测之前不得移出或拒绝。
- **single-flight 与 epoch**：并发同 key、leader 取消、配置清空缓存。期望：只发一次探测。旧 epoch 结果不写缓存、不通知等待者。leader 失败不令等待者卡死。
- **复用样本计量**：缓存命中、Host 合并、等待者共享真实探测。期望：guard `tested` 按唯一真实探测计数。只有真实测量能驱动移出。复用样本不计入。
- **范围与 pending**：只有 pending 新候选的范围，或上游分组名与配置分组同名。期望：能定位且视为活跃。匹配不依赖 `Group.source_group`。
- **前端一致性**：新增运行参数与缓存控件。期望：默认值与服务端一致，沿用现有组件与令牌，无硬编码样式。

---

## 文件结构

- `src/quality/cache.rs`（新）：`ProbeCacheKey`、`ProbeCache`、LRU/TTL/epoch/统计、single-flight。
- `src/quality/gate.rs`：探测准备阶段拆分、Host 键修正、Host 合并位置。
- `src/quality/worker.rs`：接入缓存与 single-flight、复用样本计量、范围工作项。
- `src/quality/commit.rs`：缓存复用结果的字段与账本跳过规则。
- `src/quality/hooks.rs`：缓存配置联动、按源清理。
- `src/quality/state.rs`、`src/quality/schedule.rs`、`src/http/routes/quality.rs`：`RunScope` 新变体、校验、统计接口、请求字段。
- `src/state.rs`、`src/config/model.rs`、`src/config.rs`：缓存字段、`AppState.probe_cache`。
- `frontend/src/api.ts`、`frontend/src/quality-page.tsx`、`frontend/src/overview.tsx`（如概览数据在此）：前端。

---

### Task 1: ProbeCache 核心与缓存配置字段

**Files:**
- Create: `src/quality/cache.rs`
- Modify: `src/quality/mod.rs`
- Modify: `src/config/model.rs`（`QualityCfg` 三个字段）、`src/config.rs`（`validate_quality` 与测试）
- Modify: `src/state.rs`（`ProbeCache` 字段，默认关闭）

**Interfaces:**
- Consumes: 前置计划的 `StoredMeasurement`、`ProbeMode`、`ProbeLimits`、`Config`。
- Produces:

```rust
pub const PROBE_CACHE_KEY_DOMAIN: &str = "quality-probe-cache:v1";

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ProbeCacheKey(String);
impl ProbeCacheKey { pub fn as_hex(&self) -> &str; }

#[derive(Debug, Clone)]
pub struct ProbeKeyInputs<'a> {
    pub actual_url: &'a str,
    pub resolver_fingerprint: &'a str, // 解析脚本 + 参数 + 配置 URL 指纹
    pub mode: ProbeMode,
    pub ffprobe_executed: bool,
    pub ffprobe_ready: bool,
    pub max_resolution_px: Option<u32>,
    pub limits: &'a ProbeLimits,
    pub headers: &'a [(String, String)],
    pub proxy_identity: &'a str,
}
pub fn probe_cache_key(inputs: &ProbeKeyInputs<'_>) -> ProbeCacheKey;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Capabilities { pub reachability: bool, pub playlist: bool, pub speed: bool, pub ffprobe: bool }
impl Capabilities { pub fn required(mode: ProbeMode, ffprobe: bool) -> Self; pub fn covers(&self, required: Self) -> bool; }

#[derive(Debug, Clone)]
pub struct CachedProbe {
    pub measurement: StoredMeasurement,
    pub mode: ProbeMode,
    pub capabilities: Capabilities,
    pub measured_at: i64,
    pub complete: bool,
}

#[derive(Debug, Clone)]
pub enum CacheLookup { Hit(CachedProbe), Expired, Miss }

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CacheStats {
    pub entries: usize, pub hits: u64, pub misses: u64, pub expired: u64, pub evicted: u64,
    pub single_flight_merged: u64, pub bypassed: u64, pub epoch: u64,
}

pub struct ProbeCache { /* Mutex 内部状态 */ }
impl ProbeCache {
    pub fn new() -> Self;
    /// 应用配置。enabled=false 或 ttl=0 时清空并递增 epoch；返回是否递增了 epoch。
    pub fn configure(&self, enabled: bool, ttl_secs: u64, max_entries: usize) -> bool;
    pub fn epoch(&self) -> u64;
    pub fn clear_and_bump_epoch(&self) -> u64;
    pub fn get(&self, key: &ProbeCacheKey, now: std::time::Instant, epoch: u64) -> CacheLookup;
    pub fn put(&self, key: ProbeCacheKey, value: CachedProbe, now: std::time::Instant, epoch: u64) -> bool;
    pub fn remove_keys(&self, keys: &[ProbeCacheKey]) -> usize;
    pub fn stats(&self) -> CacheStats;
}
```

配置字段：

- `probe_cache_enabled: bool` 默认 `false`（Task 5 完成后翻为 `true`）。
- `probe_cache_ttl_secs: u64` 默认 `120`，范围 `0..=600`。
- `probe_cache_max_entries: usize` 默认 `2048`，范围 `16..=16384`。
- 若存在未开放的 `probe_cache_negative_ttl_secs` 字段则删除；不得保留死字段。
- `validate_quality` 错误文案：`quality.probe_cache_ttl_secs 必须在 0–600 之间`、`quality.probe_cache_max_entries 必须在 16–16384 之间`。
- `AppState` 增加 `pub probe_cache: Arc<ProbeCache>`，`new` 中用当前配置 `configure`。

- [ ] **Step 1: 写失败测试**

`src/quality/cache.rs::tests`：

```rust
fn inputs<'a>(url: &'a str, limits: &'a ProbeLimits, headers: &'a [(String, String)]) -> ProbeKeyInputs<'a> {
    ProbeKeyInputs { actual_url: url, resolver_fingerprint: "r0", mode: ProbeMode::Speed,
        ffprobe_executed: false, ffprobe_ready: false, max_resolution_px: None,
        limits, headers, proxy_identity: "direct" }
}

#[test]
fn probe_cache_key_changes_for_every_measurement_input() {
    // 以基础输入为基准，逐个改变：
    // actual_url、resolver_fingerprint、mode、ffprobe_executed、ffprobe_ready、max_resolution_px、
    // timeout、speed_timeout、max_playlist_bytes、max_sample_bytes、max_sample_secs、
    // sample_segments、ffprobe_timeout、ffprobe_sample_bytes、ffprobe_min_speed_mib、
    // headers 值、proxy_identity；每个都断言 key 不同
}

#[test]
fn headers_are_normalized_by_name_case_and_order() {
    // [("Authorization", "A")] == [("authorization", "A")]；顺序交换 key 相同；
    // 值不同或 name 不同则 key 不同
}

#[test]
fn key_is_length_prefixed_sha256() {
    // as_hex().len() == 64；边界拼接反例：("ab","c") 与 ("a","bc") key 不同
}

#[test]
fn cache_key_includes_mode_so_modes_never_share_entries() {
    // 相同 URL 与参数，mode Full 与 Playlist 生成不同 key；
    // 用 Full 写入后以 Playlist key 查询为 Miss
}

#[test]
fn cache_ttl_expiry_uses_monotonic_now() {
    let cache = ProbeCache::new();
    cache.configure(true, 10, 16);
    let t0 = std::time::Instant::now();
    let key = probe_cache_key(&inputs("http://a/1", &limits(), &[]));
    cache.put(key.clone(), cached_probe(), t0, cache.epoch());
    assert!(matches!(cache.get(&key, t0 + std::time::Duration::from_secs(9), cache.epoch()), CacheLookup::Hit(_)));
    assert!(matches!(cache.get(&key, t0 + std::time::Duration::from_secs(10), cache.epoch()), CacheLookup::Expired));
}

#[test]
fn cache_lru_evicts_oldest_and_limits_entries() {
    // max_entries=2；放入 3 个不同 key；entries==2，最旧被驱逐，evicted 计数 1
}

#[test]
fn epoch_bump_rejects_stale_put_and_clear_removes_all() {
    // put 时用旧 epoch 返回 false；clear 后 entries==0，epoch+1，统计保留累计计数
}

#[test]
fn reconfigure_shrinks_entries_and_disabling_bumps_epoch() {
    // max_entries 由 4 降到 2 立即裁剪；enabled=false 或 ttl=0 -> 清空、epoch+1；恢复开启不复活
}
```

`src/config.rs` 测试：

```rust
#[test]
fn probe_cache_config_defaults_and_bounds() {
    let config = Config::default();
    assert!(!config.quality.probe_cache_enabled);
    assert_eq!(config.quality.probe_cache_ttl_secs, 120);
    assert_eq!(config.quality.probe_cache_max_entries, 2048);
    for (ttl, ok) in [(0u64, true), (600, true), (601, false)] {
        let mut changed = config.clone();
        changed.quality.probe_cache_ttl_secs = ttl;
        assert_eq!(crate::config::validate(&changed).is_ok(), ok, "ttl={ttl}");
    }
    for (entries, ok) in [(15usize, false), (16, true), (16384, true), (16385, false)] {
        let mut changed = config.clone();
        changed.quality.probe_cache_max_entries = entries;
        assert_eq!(crate::config::validate(&changed).is_ok(), ok, "entries={entries}");
    }
    let json = serde_json::to_string(&config.quality).unwrap();
    assert!(!json.contains("negative"));
}
```

- [ ] **Step 2: 运行测试确认失败**

Run: `cargo test quality::cache::tests && cargo test probe_cache_config_defaults_and_bounds`
Expected: FAIL。

- [ ] **Step 3: 实现 ProbeCache 与配置**

按 Spec §11.1–§11.3、§11.5、§11.7 实现：

- `probe_cache_key`：用 `encode_length_prefixed` 编码域前缀与全部输入；headers 先按名称小写排序，再原样配对值；`limits` 排除 `ffprobe_path`；`Duration` 取秒或毫秒整数；`f64` 用 `to_bits`。SHA-256 十六进制。
- `ProbeCache` 内部用单 `Mutex<CacheInner>`：`entries: Vec/LRU`（可用 `Vec` + 访问序号或 `HashMap` + 双向链表；条目上限 ≤ 16384，简单 `VecDeque`/`HashMap` 实现即可）、`ttl_secs`、`max_entries`、`enabled`、`epoch`、累计统计、`last_epoch`。`get` 先判 `enabled`；命中且未过期 → 更新访问序、`hits += 1`；过期 → 删除、`expired += 1`、返回 `Expired`；未命中 → `misses += 1`、`Miss`。`put` 检查 enabled、epoch、TTL>0；清理过期；插入更新访问序；超限时驱逐最久未用条目并 `evicted += 1`。
- `configure`：enabled 变 false、ttl 变 0 或质量关闭时清空并 `epoch += 1`；max_entries 缩小时立即清理最旧条目。返回是否递增 epoch。
- `remove_keys` 按 key 删除，返回删除数。
- 日志不打印 URL 与请求头；如打印 key 只用 `as_hex()`。

- [ ] **Step 4: 运行测试确认通过**

Run: `cargo test quality::cache::tests && cargo test probe_cache_config_defaults_and_bounds && cargo test`
Expected: PASS。

- [ ] **Step 5: 提交**

```bash
git add src/quality/cache.rs src/quality/mod.rs src/config/model.rs src/config.rs src/state.rs
git commit -m "feat: add probe measurement cache with TTL, LRU, epoch, and stats"
```

---

### Task 2: single-flight 与 worker 探测接入

**Files:**
- Modify: `src/quality/cache.rs`
- Modify: `src/quality/gate.rs`（拆分探测准备与执行阶段）
- Modify: `src/quality/probe.rs`、`src/quality/rules.rs`（`ffprobe_skipped` 标志、输出结构）
- Modify: `src/quality/worker.rs`
- Modify: `src/quality/commit.rs`（`cached` 与账本跳过规则）
- Modify: `src/quality/task_store.rs`（`StoredMeasurement.complete` 写入，默认 true）

**Interfaces:**
- Consumes: Task 1 的 `ProbeCache`、前置计划的 `ProbeOutcome`、`SampleSummary`、`WorkItem`、`commit_single`/`commit_parent`。
- Produces:

```rust
// src/quality/cache.rs
#[derive(Debug, Clone)]
pub struct FlightOutcome {
    pub measurement: StoredMeasurement,
    pub measured_at: i64,
    pub complete: bool,   // false: 不写缓存（probe_error、ffprobe_skipped、预算截断）
    pub probe_group: String,
}

pub enum FlightTicket {
    Cached(CachedProbe),
    Leader(FlightLeader),
    Waiter(FlightWaiter),
}
pub struct FlightLeader { /* 内部句柄 */ }
pub struct FlightWaiter { /* 内部句柄 */ }

pub enum FlightAwait { Shared(FlightOutcome), Cancelled, Retry }

impl ProbeCache {
    pub fn join_flight(
        &self, key: ProbeCacheKey, required: Capabilities, bypass: bool, now: std::time::Instant,
    ) -> FlightTicket;
    /// 原子完成：写缓存（若 cacheable 且 epoch 一致）→ 移除在途 → 通知等待者。
    pub fn complete_flight(&self, leader: FlightLeader, outcome: FlightOutcome, now: std::time::Instant, cacheable: bool) -> bool;
    /// leader 取消或错误：移除在途并通知等待者 Retry（各自重新 join，只有一个成为新 leader）。
    pub fn abort_flight(&self, leader: FlightLeader);
    pub async fn wait_flight(&self, waiter: FlightWaiter, cancel: CancelFlag) -> FlightAwait;
}

// src/quality/gate.rs
pub(crate) struct PreparedProbe {
    pub probe_url: String,
    pub resolver_fingerprint: String,
    pub mode: ProbeMode,
    pub ffprobe_executed: bool,
    pub ffprobe_skipped: bool,
    pub host_key: Option<String>,
    pub headers: Vec<(String, String)>,
    pub proxy: Option<ProxyCfg>,
    pub limits: ProbeLimits,
}
pub(crate) async fn prepare_probe(
    state: &Arc<AppState>, config: &Config, candidate: &Candidate, resolve: bool,
) -> PreparedProbe;

// src/quality/probe.rs / rules.rs
// ProbeOutput 与 CandidateOutcome 增加 pub ffprobe_skipped: bool（现有构造点补 false）；
// probe::probe 在因配额/速度门槛跳过 ffprobe 时置 true。Measurement 不增加字段。

// src/quality/worker.rs
pub(crate) struct WorkerProbeResult {
    pub outcome: CandidateOutcome,
    pub class: SampleClass,
    pub measured_at: i64,
    pub cached: bool,
    pub cacheable: bool,
    pub probe_group: String,
}
```

- [ ] **Step 1: 写失败测试**

`src/quality/cache.rs::tests`：

```rust
#[tokio::test]
async fn single_flight_merges_concurrent_same_key_into_one_probe() {
    // 8 个并发 join 同一 key；1 个 Leader，7 个 Waiter；leader 完成后 wait 均得 Shared 同 probe_group；
    // stats.single_flight_merged == 7，entries == 1
}

#[tokio::test]
async fn cached_entry_serves_after_completion() {
    // leader 完成后，新 join 返回 Cached，不成为 Leader
}

#[tokio::test]
async fn probe_error_is_shared_but_not_cached() {
    // leader 返回 probe_error 且 complete=false；等待者得到 Shared；缓存 entries == 0
}

#[tokio::test]
async fn incomplete_measurement_is_not_cached_or_shared_as_complete() {
    // ffprobe_skipped -> cacheable=false；新 join 重新成为 Leader
}

#[tokio::test]
async fn waiter_cancel_does_not_block_leader() {
    // waiter 的 cancel 置位；wait 返回 Cancelled；leader 正常完成并写缓存
}

#[tokio::test]
async fn leader_abort_promotes_one_waiter() {
    // leader abort -> 所有等待者得到 Retry；重新 join 时仅 1 个 Leader，其余 Waiter；
    // 新 leader 完成 -> 全部 Shared
}

#[tokio::test]
async fn epoch_bump_invalidates_inflight_and_waiters() {
    // leader 探测中 clear_and_bump_epoch；leader complete 返回 false 不写缓存；
    // 等待者被唤醒为 Cancelled；新请求成为 Leader
}

#[tokio::test]
async fn bypass_skips_cache_read_and_wait_and_writes_cache_after() {
    // 已有缓存与在途 leader 时 bypass join 返回未注册 Leader，不等待；
    // 完成后直接 put 刷新该 key；stats.bypassed 加 1，single_flight_merged 不变
}
```

`src/quality/worker.rs::tests`：

```rust
#[tokio::test]
async fn probe_task_uses_cached_pass_without_prober_and_marks_cached() {
    // 预置缓存测量（满足当前规则）：不调用 Prober；sample.class == CacheReuse；
    // commit 结果 cached=true、measured_at=缓存 measured_at、next_check_at=measured_at+interval；
    // 账本不新增、不推进；guard tested 不计该样本
}

#[tokio::test]
async fn cached_failed_verdict_triggers_real_probe() {
    // 预置缓存测量在当前规则下判定失败：必须调用 Prober；真实失败可生成 removed/rejected；
    // 结果与账本基于真实探测；guard 计入真实样本
}

#[tokio::test]
async fn cache_hit_failure_reroute_counts_as_miss_and_success_hit_counts_as_hit() {
    // stats 计数断言
}

#[tokio::test]
async fn manual_bypass_skips_ledger_cache_and_single_flight() {
    // 同时有新鲜 admitted 账本、有效缓存、进行中 single-flight；
    // task.bypass_cache=true -> 发起独立真实探测；完成后刷新缓存与账本；
    // 结果 cached=false、measured_at=本次探测时间
}

#[tokio::test]
async fn single_flight_waiter_is_real_sample_with_shared_probe_group() {
    // 两个同 key 候选并发不同任务或同任务：leader 真实探测，等待者拿到 Shared；
    // 等得者在结果里 cached=false；两样本 probe_group 相同；guard tested 只计 1；
    // 失败的等待者候选仍按真实测量处理（可移除）
}

#[tokio::test]
async fn ffprobe_skipped_measurement_is_not_reused_from_cache_or_ledger() {
    // 不完整测量 complete=false：不入缓存；账本 measured 行不得作为复用进入判定
}

#[test]
fn prepare_probe_returns_resolved_url_and_resolver_fingerprint() {
    // 无解析脚本：probe_url == candidate.url，resolver_fingerprint 非空且随脚本/参数变化
    // 有解析脚本：probe_url 为解析后 URL，fingerprint 覆盖脚本与配置 URL
}
```

- [ ] **Step 2: 运行测试确认失败**

Run: `cargo test single_flight && cargo test probe_task_uses_cached_pass && cargo test prepare_probe_`
Expected: FAIL。

- [ ] **Step 3: 实现 single-flight 与探测接入**

- `join_flight`（锁内原子）：
  1. `bypass=true`：只 `bypassed += 1`，不计命中或未命中；返回未注册的 `Leader`（`probe_group = uuid`，捕获 epoch）。不加入在途表。
  2. 非 bypass：查缓存，命中且 `capabilities.covers(required)` 且未过期 → `Cached`，`hits += 1`（注意：`get` 的内部计数与这里避免重复；统一在 join 内计数）。若能力不覆盖或过期，按未命中/过期处理。
  3. 在途表存在同 key 且 epoch 一致 → `Waiter`，`single_flight_merged += 1`（在等待结果产生时算合并）。
  4. 否则插入在途条目（含 epoch、oneshot 发送端），返回 `Leader`。
  5. 缓存过期/删除判定后可复用 `get`，但统计只计一次。
- `complete_flight`（单锁内）：
  - 校验 `leader.epoch == current_epoch`；不等 → 移除在途、不写缓存、不通知等待者（等待者已由 epoch bump 取消）。
  - 若 `cacheable && outcome.complete` → 写缓存（能力按 `outcome` 所需档位，`measured_at` 取自输入）；不论是否完整都移除在途并通知等待者 `Shared(outcome)`（`probe_error` 也可共享真实结果，但 `complete=false` 保证不缓存）。
  - 返回是否写入缓存/完成成功。
- `abort_flight`：移除在途（若仍是当前 leader），通知等待者 `Retry`。
- `wait_flight`：`tokio::select!` 等待 oneshot 与 `cancel` 状态变化（取消可用轮询或 `Notify`；使用 `tokio::time::sleep(50ms)` 轮询 `is_cancelled` 亦可接受，但更优是 `Notify`）。取消返回 `Cancelled` 且不获取探测许可。等待者超时由 worker 批次预算控制（同一 `budget`）。
- `clear_and_bump_epoch` 实现：清空缓存与在途表；对每个在途条目发送 `Cancelled`（通过 `FlightAwait` 通知）；epoch 递增。
- 拆分 `gate::prepare_probe`：从 `probe_candidate` 提取解析脚本、解析后 URL、实际模式（含 DASH 回退）、host key、headers、proxy、`ProbeLimits`。`resolver_fingerprint` 用解析脚本函数/参数与配置 URL 的哈希（查看 `resolver::resolve` 的输入，取现有配置字段；无法取得脚本时用空指纹 + 配置 URL 哈希）。保留旧 `probe_candidate` 对旧引擎的行为（调用 `prepare_probe` + 无缓存探测）。
- worker 探测流程替换为：
  1. 账本复用检查（遵守 `bypass_cache`；Task 10 已有，补充：不完整测量不得复用）。
  2. 若 `probe_cache_enabled` 为真：Source 与 ManualChannel 候选都使用缓存。`task.bypass_cache=true` 时走绕过分支。
     - `cache.join_flight(key, required, bypass, now_instant)`。
     - `Cached(c)`：用 `evaluate(&candidate.rules, &measurement)` 判定。
       - 通过：构造 sample `class=CacheReuse`、`cached=true`、`measured_at=c.measured_at`、outcome 由 verdict；不调用 Prober；不写账本。
       - 失败：丢弃命中 → 继续真实探测（按 `bypass=false` 的非缓存路径；直接探测或加入 single-flight，需查在途表可再次 `join_flight`，实现时把缓存查询与探测分开，失败时调用 `probe_real`）。
     - `Leader(l)`：执行真实探测（仅在探测前获取全局 probe 许可、capture/ffprobe 许可）。完成后：
       - 若取消：`abort_flight(l)`；不写账本。
       - `probe_error`：`complete_flight(l, outcome { complete:false, ... }, cacheable=false)`；等待者共享但缓存不写。
       - 完整测量：`complete_flight(l, outcome { complete:true, ... }, cacheable = !ffprobe_skipped && !truncated)`。若 `bypass=true` 的未注册 leader，改为 `cache.put`（仅完整且非 `probe_error`）。
       - 写账本测量行（真实探测）。账本测量行可在探测后立即可写；`probe_error` 也写 `measured` 行（按前置计划规则）。注意 `ffprobe_skipped` 测量行标记不完整（见下）。
     - `Waiter(w)`：不获取探测许可，`wait_flight`。`Shared(outcome)` → 构造真实探测样本 `class=RealProbe`、`cached=false`、`measured_at=outcome.measured_at`、`probe_group=outcome.probe_group`；不调用 Prober。等待者用自己的候选指纹写一行 `measured` 账本（`checked_at = measured_at`，同一真实测量），供自己的重试与 next_check 使用。`Cancelled` → 取消样本；`Retry` → 回到 join 循环（同一批预算内）。
- `StoredMeasurement.complete` 由 `WorkerProbeResult` 决定：`!candidate_outcome.ffprobe_skipped && !budget_cut`；`probe_error` 记 `complete = false` 或按 `probe_error` 分支不入缓存。账本复用要求 `complete == true`。缓存 `CachedProbe.complete` 与之一致。`ProbeOutput`/`CandidateOutcome` 增加 `ffprobe_skipped: bool`（默认 false）；`probe::probe` 因配额或速度门槛跳过 ffprobe 时置 true。
- commit 调整（`commit.rs`）：
  - `SampleClass::CacheReuse` 与 `HostReuse`：结果 `cached=true`、`measured_at` 取样本；`next_check_at` 通过类用 `measured_at + interval`（失败类不会出现，失败已走真实探测）；不写账本 verdict；通过时清 pending、`attempts` 不变；`first_fail_at` 保持。
  - `LedgerVerdictReuse`：`cached=true`；不写账本（已有通过行），不改 `checked_at`；结果 `next_check_at = measured_at + interval`。
  - `LedgerMeasurementReuse`：`cached=false`；真实测量决定失败可移除；写账本 verdict。
  - `RealProbe`：`cached=false`；写账本 verdict。
  - `probe_group` 去重计量 guard：`tested` 只对 `RealProbe`/`LedgerMeasurementReuse` 按 `(source_id, probe_group)` 去重；`CacheReuse`/`HostReuse`/`LedgerVerdictReuse` 排除；`removals` 只来自真实测量（`RealProbe`/`LedgerMeasurementReuse`）。
- 统计：`CacheStats.single_flight_merged`、`hits`、`misses`、`expired`、`bypassed` 全部更新。运行摘要 `cache_reused` 统计 `CacheReuse` 样本，`real_probes` 统计真实 Prober 调用（leader 一次，等待者共享不计）。

- [ ] **Step 4: 运行测试确认通过**

Run: `cargo test single_flight && cargo test probe_task_uses_cached_pass && cargo test cached_failed_verdict && cargo test manual_bypass && cargo test prepare_probe_ && cargo test`
Expected: PASS。

- [ ] **Step 5: 提交**

```bash
git add src/quality/cache.rs src/quality/gate.rs src/quality/worker.rs src/quality/commit.rs src/quality/task_store.rs
git commit -m "feat: share probe measurements with single-flight and cached verdict handling"
```

---

### Task 3: Host 缓存修正与复用计量

**Files:**
- Modify: `src/quality/gate.rs`
- Modify: `src/quality/worker.rs`
- Modify: `src/quality/cache.rs`（如复用 key 构造 helper）

**Interfaces:**
- Consumes: Task 2 的 `WorkerProbeResult`、single-flight、`RunMemo`。
- Produces:
  - `gate::host_cache_key(candidate, prepared) -> Option<String>`（十六进制 SHA-256，≥ 128 位）改为包含实际 host 探测档位、`max_resolution_px` 与全部 `ProbeLimits`、headers 归一化与代理身份；使用长度前缀规范序列化 + SHA-256 构造，域前缀 `quality-host-cache:v1`；`RunMemo.by_host: HashMap<String, Measurement>`；`PreparedProbe.host_key` 同步为 `Option<String>`。
  - `gate::probe_candidate` 的 Host 合并在 URL 缓存/single-flight 结果之后按调用方规则应用；Host 合并结果标记 `SampleClass::HostReuse`（`cached=true`）；不写入 ProbeCache，不参与 single-flight 结果共享。
  - Host 复用样本不进入 guard 的 `tested`/`removals`。

- [ ] **Step 1: 写失败测试**

`src/quality/gate.rs::tests`：

```rust
#[test]
fn host_cache_key_changes_with_mode_resolution_and_limits() {
    // 基准候选；改变实际档位、max_resolution_px、timeout_secs、sample_secs、ffprobe 参数、
    // headers 值/顺序/大小写、代理身份 -> key 变化或保持（headers 大小写与顺序不变化）
}

#[test]
fn host_cache_key_differs_for_different_hosts_and_schemes() {
    // http 与 https 同 host、不同端口 -> key 不同
}

#[test]
fn host_merge_is_skipped_when_host_cache_disabled() {
    // rules.host_cache=false -> 不读取 Host 条目
}
```

`src/quality/worker.rs::tests`：

```rust
#[tokio::test]
async fn host_reuse_is_marked_cached_and_not_shared_between_workers() {
    // 同 host 两个候选在同一个任务内可复用速率/延迟：sample.class == HostReuse、cached=true；
    // 两个不同任务的 RunMemo 不共享 Host 条目
}

#[tokio::test]
async fn host_reuse_not_inserted_into_probe_cache_or_single_flight() {
    // leader 只做直接探测结果写入缓存；Host 合并后的测量不出现在缓存值中；
    // 等待者拿到 direct 结果，不拿 host 合并值
}

#[tokio::test]
async fn host_reuse_failed_verdict_triggers_real_probe() {
    // Host 合并的速率导致 speed 失败 -> 必须对该候选真实探测；
    // 真实探测失败才可移除并计入 guard；复用样本不计入 tested
}

#[tokio::test]
async fn host_reuse_pass_not_counted_in_guard() {
    // 一个 HostReuse 通过 + 一个 RealProbe 失败；guard.tested == 1，removals 只反映真实失败
}
```

- [ ] **Step 2: 运行测试确认失败**

Run: `cargo test host_cache_key && cargo test host_reuse`
Expected: FAIL。

- [ ] **Step 3: 实现 Host 修正**

- 重写 `host_cache_key`：输入实际 host 或完整 URL 的 scheme/host/port、实际模式、`max_resolution_px`、`ProbeLimits`（不含 `ffprobe_path`）、规范化 headers（大小写与顺序归一）、代理身份。用 `encode_length_prefixed`（前缀 `quality-host-cache:v1`）与 SHA-256，返回十六进制 `String`。`RunMemo.by_host` 键改为 `String`。
- 流程顺序调整为：解析并准备 → 检查 URL 缓存/single-flight 命中 → 若无 URL 缓存可用，执行真实直接探测（leader）→ 若 `host_cache` 适用且非 Full+ffprobe：从任务级 `RunMemo` 查 Host 条目并合并速率/延迟 → 若合并后的判定通过，标记 `HostReuse`/`cached=true`，结束；若判定失败，丢弃合并值并执行真实探测（不带 Host 合并）→ 直接探测结果写缓存/账本（不含 Host 合并值）；直接结果按 `host_cache` 规则写入任务级 Host 表供同任务后续候选合并。
- `WorkerProbeResult` 增加 `host_reused: bool` 或由 `class == HostReuse` 表示；commit 与 guard 按 `SampleClass` 区分。
- Host 复用样本的结果 `cached=true`、`measured_at` = Host 原测量时间；`next_check_at = measured_at + interval`（通过类）。

- [ ] **Step 4: 运行测试确认通过**

Run: `cargo test host_cache_key && cargo test host_reuse && cargo test`
Expected: PASS。

- [ ] **Step 5: 提交**

```bash
git add src/quality/gate.rs src/quality/worker.rs src/quality/cache.rs
git commit -m "fix: correct host cache keys and isolate reused host measurements"
```

---

### Task 4: 范围扩展——`source_group` 与 `source_channel`

**Files:**
- Modify: `src/quality/state.rs`（`RunScope`）
- Modify: `src/quality/schedule.rs`（`scope_exists`、`scope_has_active`、工作项过滤）
- Modify: `src/quality/worker.rs`（范围匹配）
- Modify: `src/http/routes/quality.rs`（请求解析与字段校验）
- Modify: 所有匹配 `RunScope` 的位置（由编译器指出）

**Interfaces:**
- Consumes: 前置计划 `PendingRow`、`PendingPayload`、`TaskStore`、`enqueue_manual_run`、`build_detect_work`。
- Produces:

```rust
pub enum RunScope {
    All,
    Source(String),
    Group(String),
    Channel(String, String),
    UpstreamGroup { source_id: String, name: String },
    SourceKey { source_id: String, key: String },
}

// src/quality/schedule.rs
pub fn scope_exists(config: &Config, pending: &TaskStore, scope: &RunScope) -> bool;
pub fn scope_has_active(config: &Config, pending: &TaskStore, scope: &RunScope) -> bool;
pub fn pending_matches_scope(
    config: &Config, scope: &RunScope, row: &PendingRow, payload: &PendingPayload,
) -> bool;

// src/http/routes/quality.rs 请求字段
// scope = "source_group": 必填 source + group
// scope = "source_channel": 必填 source + key
// 不得与旧 id 混用；所有字段先 trim；空值、NUL、超过 512 字符 -> 400
```

- [ ] **Step 1: 写失败测试**

`src/http/routes/quality.rs::tests`：

```rust
#[test]
fn parse_source_group_and_source_channel_requests() {
    // {scope:"source_group", source:"s1", group:"新闻"} -> UpstreamGroup{s1,"新闻"}
    // {scope:"source_channel", source:"s1", key:"k1"} -> SourceKey{s1,"k1"}
}

#[test]
fn parse_rejects_mixed_or_invalid_scope_fields() {
    // source_group 带 id -> 400；source_group 缺 group -> 400；
    // 空白、NUL、超 512 字符 -> 400；旧 scope 行为不变
}
```

`src/quality/schedule.rs::tests`：

```rust
#[test]
fn upstream_group_scope_matches_materialized_and_pending() {
    // 物化频道 extra["group_title"] == "新闻" 命中；
    // pending 新候选 payload.channel.source_group == "新闻" 命中；
    // Group.source_group 同名字段不参与匹配
}

#[test]
fn source_key_scope_matches_current_existing_and_planned_key_once() {
    // 当前 source_key 命中；pending existing_key 或 planned_key 命中；
    // 同频道同时命中多键时只计一次
}

#[test]
fn scope_exists_and_active_allow_pending_only_upstream_group_and_source_key() {
    // 仅存在 pending 新候选的源分组/源键 -> scope_exists == true；
    // 未免检 -> scope_has_active == true；若规则关闭/免检 -> false
}

#[test]
fn config_group_scope_includes_pending_resolving_to_group() {
    // pending 的目标解析为 gid（merge_id 或 find_target_group）-> Group(gid) 命中
}
```

`src/quality/worker.rs::tests`：

```rust
#[tokio::test]
async fn detect_work_for_source_group_and_source_channel_includes_pending() {
    // 周期：源分组范围只取到期 pending 与物化频道；手动：全部；
    // 源频道范围仅匹配的 pending/频道；只有 pending 的范围可创建父运行
}
```

- [ ] **Step 2: 运行测试确认失败**

Run: `cargo test parse_source_group && cargo test upstream_group_scope && cargo test scope_exists_and_active`
Expected: FAIL。

- [ ] **Step 3: 实现范围与解析**

- `RunScope` 增加两个变体；提供 `scope_label()`（用于任务键、错误信息与日志）与 `scope_exists`/`scope_matches` 更新。`RunTrigger`/`ParentRun` 比较与去重继续用 `RunScope` 相等。
- 请求解析：
  - `scope` 字段允许值 `all|source|group|channel|source_group|source_channel`。其他返回 400。
  - `source_group`：`source` 与 `group` 必填；`id` 必须缺失（存在即 400）；`key` 若存在也视为混用 -> 400。
  - `source_channel`：`source` 与 `key` 必填；`id`/`group` 必须缺失。
  - 字段校验函数 `validate_scope_field(label, value) -> Result<String, ApiError>`：trim；空、含 `\0`、chars().count() > 512 → 400。错误沿用现有参数错误类型。
- 匹配：
  - 物化频道上游分组读 `channel.extra["group_title"]`（与 `exempt.rs` 现有读取方式一致），不得读 `Group.source_group`。
  - pending 行的上游分组一律取 `payload.channel.source_group`。`UrlChange` 也用新候选的上游分组。
  - `SourceKey` 匹配顺序：当前配置中该源 `channel.source_key == key` → 命中该频道的物化身份与对应 pending 现有身份；pending 行 `existing_key == key` 或 `planned_key == key` → 命中；去重：每个候选/频道只处理一次（用 `(gid,cid)` 或 pending id 去重）。
  - `Group(gid)`：物化频道按 group.id == gid；pending 按 `payload.group.merge_id == gid`，或按当前配置 `find_target_group(groups, source, payload.group)` 解析出的组 id == gid；无法解析不包含。
  - `scope_exists`：`Source(id)` 源存在；`UpstreamGroup{source_id,name}` 源存在且在物化或 pending 中存在该上游分组；`SourceKey` 源存在且物化或 pending 存在该 key；`Group` 配置分组存在；`Channel` 存在；`All` 总有源或手动频道。
  - `scope_has_active`：范围内存在至少一个未免检的对象（物化频道或 pending 候选）。规则关闭的频道仍计入 active，因为 measure_only 可运行。只排除免检对象与质量全局关闭下的 pending（此时 pending 应已清理）。
- 工作项过滤与父子槽：`build_detect_work` 使用 `pending_matches_scope` 与物化匹配函数，为 `UpstreamGroup`/`SourceKey` 生成单个 `Source(source_id)` 槽子任务；任务键 scope 使用 `scope_label()`。
- 旧请求兼容：`group` 仍为配置分组；响应与队列行为沿用前置计划。

- [ ] **Step 4: 运行测试确认通过**

Run: `cargo test parse_source_group && cargo test upstream_group_scope && cargo test source_key_scope && cargo test scope_exists_and_active && cargo test detect_work_for_source_group && cargo test`
Expected: PASS。

- [ ] **Step 5: 提交**

```bash
git add src/quality/state.rs src/quality/schedule.rs src/quality/worker.rs src/http/routes/quality.rs
git commit -m "feat: add upstream group and source key quality scopes"
```

---

### Task 5: 缓存配置联动、统计接口与默认值启用

**Files:**
- Modify: `src/quality/hooks.rs`、`src/state.rs`（post-commit 调 `ProbeCache::configure`、worker 扩缩）
- Modify: `src/quality/schedule.rs` / `src/quality/worker.rs`（统计汇总到运行摘要）
- Modify: `src/http/routes/quality.rs`（状态接口 `cache` 字段）
- Modify: `src/config/model.rs`（最终默认 `probe_cache_enabled = true`）与测试
- Modify: `frontend/src/api.ts`（类型）

**Interfaces:**
- Consumes: Task 1–4、前置计划 `HookEffects`、`apply_post_commit`。
- Produces:
  - `HookEffects.cache_epoch_bump` 由钩子按规则置位；`apply_post_commit` 调用 `state.probe_cache.configure(new.quality.probe_cache_enabled && new.quality.enabled, new.quality.probe_cache_ttl_secs, new.quality.probe_cache_max_entries)`；返回的 epoch 变化时记录日志。同时在 `ProbeRuntime`/worker 池应用 `worker_count`/`concurrency` 新值（前置计划 Task 9 的控制任务可读取配置，这里确保 hook 后立即生效）。
  - 状态接口 `GET /api/quality/status` 响应增加：

```json
{
  "cache": {
    "entries": 0, "hits": 0, "misses": 0, "expired": 0, "evicted": 0,
    "single_flight_merged": 0, "bypassed": 0, "epoch": 0
  }
}
```

  - 运行摘要接口的 `real_probes`、`cache_reused`、`host_reused` 来自 `ParentRun.stats`（`TaskStats` 同名计数或转换）。

- [ ] **Step 1: 写失败测试**

`src/quality/hooks.rs::tests`：

```rust
#[tokio::test]
async fn disabling_cache_or_zero_ttl_clears_entries_and_bumps_epoch() {
    // 预置缓存条目与 epoch；配置 probe_cache_enabled true->false 或 ttl 120->0；
    // 应用钩子后 entries==0 且 epoch 递增；重新开启后旧条目不存在
}

#[tokio::test]
async fn quality_off_or_queue_rollback_clears_cache_and_bumps_epoch() {
    // quality.enabled true->false -> 清空并 epoch+1；
    // quality.queue_enabled true->false（回滚旧门控）同样清空并 epoch+1
}

#[tokio::test]
async fn shrinking_max_entries_trims_cache_immediately() {
    // max_entries 4->2，已有 3 条 -> 立即剩 2 条
}

#[tokio::test]
async fn timeout_and_rule_edits_do_not_clear_cache_but_change_keys() {
    // 改 timeout_secs 或 rules.min_speed_mib：缓存条目仍存在（不清空）；
    // 新探测 key 与旧 key 不同（由 Task 1 key 测试保证）
}

#[tokio::test]
async fn deleting_a_source_does_not_clear_unrelated_cache_entries() {
    // 缓存中有源 A 与源 B 候选 key；删除源 A 的配置：
    // 能定位的 A key 被移除（若实现按 URL 列表收集）；B 条目保留；不整体清空
}
```

`src/http/routes/quality.rs::tests`：

```rust
#[test]
fn quality_status_exposes_cache_stats_fields() {
    // JSON 含 cache.entries/hits/misses/expired/evicted/single_flight_merged/bypassed/epoch
}

#[test]
fn run_summary_exposes_real_and_reused_counts() {
    // 运行状态含 real_probes、cache_reused、host_reused，类型为数字
}
```

- [ ] **Step 2: 运行测试确认失败**

Run: `cargo test disabling_cache_or_zero_ttl && cargo test quality_status_exposes_cache_stats`
Expected: FAIL。

- [ ] **Step 3: 实现联动、统计与默认值**

- `hooks.rs`：
  - 比较 `old.quality.enabled && new.quality.enabled`、`old.quality.probe_cache_enabled`/`new`、`old.quality.probe_cache_ttl_secs`/`new`：
    - 任一关闭条件成立（缓存关闭、ttl=0、质量关闭、`quality.queue_enabled` 从 true 变 false 的回滚）→ `cache_epoch_bump = true`。
  - 源删除/转手工/停用/模式切换/免检变化：不整体清空缓存。可选按源清理：用旧配置中该源频道 URL 与 pending payload URL 构造探测 key 列表后调用 `remove_keys`（需要实际模式/解析结果时无法精确构造则跳过，依赖 TTL）。把候选 key 收集放进 `HookEffects.cache_remove_keys: Vec<ProbeCacheKey>`（在 Task 5 扩展 `HookEffects`），`apply_post_commit` 调用 `state.probe_cache.remove_keys`。测试覆盖可构造的简单 URL 情形。
  - `apply_post_commit` 调用 `ProbeCache::configure` 与 `WorkerPool::set_workers`/`ProbeRuntime::reconfigure`（若尚未在配置控制任务处理）。注意 `mutate_config_with_hook` 在提交后仍持 `admission_lock`；`configure` 不跨 await，安全。
- 统计接口：
  - `GET /api/quality/status` 增加 `cache` 对象（序列化 `CacheStats`，字段名用 snake_case 同结构）。
  - 运行摘要中 `real_probes`/`cache_reused`/`host_reused` 来自父运行 `stats`。`TaskStats.real_probes` 在 Task 2 统计：每次 Prober 真实调用加一（等待者共享不增加）；`cache_reused` 为 `CacheReuse` 样本数；`host_reused` 为 `HostReuse` 样本数。聚合到父运行与单任务时都累加。
- 菜单/状态：无前端改动（Task 6）。
- 默认值启用：完成上述测试后，将 `QualityCfg::default().probe_cache_enabled` 改为 `true`，同步更新 Task 1 与配置测试断言；规则页默认值一致（Task 6）。若 `queue_enabled=false` 回滚路径，缓存仍按配置工作但旧 engine 不使用缓存（旧 `RunMemo` 保留）。

- [ ] **Step 4: 运行测试确认通过**

Run: `cargo test quality::hooks::tests && cargo test http::routes::quality::tests && cargo test`
Expected: PASS。

- [ ] **Step 5: 提交**

```bash
git add src/quality/hooks.rs src/state.rs src/quality/schedule.rs src/quality/worker.rs src/http/routes/quality.rs src/config/model.rs frontend/src/api.ts
git commit -m "feat: wire probe cache config, stats, and enable cache by default"
```

---

### Task 6: 前端——运行参数、缓存选项、结果展示与范围入口

**Files:**
- Modify: `frontend/src/api.ts`
- Modify: `frontend/src/quality-page.tsx`
- Modify: `frontend/src/style.css`（仅新增需要的令牌/类；优先复用现有类）

**Interfaces:**
- Consumes: Task 4/5 的 API 字段、`quality` 配置字段、`RunScope` 字段。
- Produces:
  - `api.ts` 类型：`QualityCfg`/配置类型加入 `worker_count`、`queue_enabled`、`probe_cache_enabled`、`probe_cache_ttl_secs`、`probe_cache_max_entries`；`QualityResult` 加入 `measured_at`、`cached`、`attempts`、`source_generation`、`guard_scope`；`QualityRun` 加入 `state`、`children`、`queue_position`、`queued_secs`、`real_probes`、`cache_reused`、`host_reused`；`QualityStatus` 加入 `cache`；`runQuality` 参数支持 `bypassCache` 与范围字段，返回类型加 `position`、`parent_run_id`、`bypass_cache`；`cancelQuality(runId?)`。
  - 规则页「运行参数」卡片新增字段；解析保存逻辑保持整份提交。
  - 手动检测对话框新增「忽略缓存」复选，默认勾选。
  - 结果页显示缓存标记与真实测量时间；概览页显示队列/运行中任务/缓存统计；规则页或来源页提供源、上游分组、源频道的手动检测入口。

- [ ] **Step 1: 修改类型与控件前先确认现有结构**

在 `quality-page.tsx` 查找「运行参数」卡片（约 1210 行）、「校验并发」字段（约 1383 行）、场景预设定义（约 77–90 行）、手动检测调用 `runQuality` 的位置与结果表格列。沿用现有表单组件（`ui.tsx` 中的开关、数字输入、提示气泡、选择框）与 CSS 类。不要新增近似按钮/输入框样式。

- [ ] **Step 2: 实现字段与交互**

- 运行参数卡片在「校验并发」后插入：
  - 工作线程：数字输入，范围 1–32，提示「同时处理的槽任务数。总探测数仍由校验并发封顶。」
  - 校验并发提示改为「所有 worker 合计的同时探测数」。
  - 检测缓存：开关（`probe_cache_enabled`）、成功缓存（秒，`probe_cache_ttl_secs`，0–600）、最大条目（`probe_cache_max_entries`，16–16384）；提示「只合并短时间内重复的探测，不替代定期检测。缓存只在内存。失败判定不复用缓存。」
  - 禁用状态：缓存关闭或秒数为 0 时，秒数/条目输入禁用或保留显示（跟随现有控件模式）。
  - 场景预设：不修改 `worker_count`、缓存字段、`queue_enabled`；预设摘要中的并发标注为「全局并发」。
- 手动检测对话框：
  - 增加「忽略缓存」复选框（默认勾选），提交时传 `bypass_cache`。
  - 范围入口：现有「全部」「频道」入口保持；为源、上游源分组、源频道增加入口并发送 `{scope:"source", id}`、`{scope:"source_group", source, group}`、`{scope:"source_channel", source, key}`。入口位置放在规则页/来源页现有作用域操作附近，复用现有按钮与下拉组件。
  - 响应展示队列位置：使用返回的 `position`/`queued` 更新提示。
- 结果页：在结果表格增加缓存复用标记（复用现有徽章类；文案「缓存」）与真实测量时间（用现有时间格式化函数），悬浮或字段说明显示 `measured_at`/`cached`。不新增颜色，使用现有语义令牌。
- 质量页概览标签（`quality-page.tsx` 的 `overview` 分支，约 661 行起）：显示排队任务数、运行中任务数、当前运行子任务进度与缓存统计（条目/命中/未命中/合并/绕过）；数据来自 `/api/quality/status`。卡片沿用现有布局与令牌。全局系统概览页（`overview.tsx`）不在本任务改。
- 所有交互元素保留可见焦点环与 `title`/可读标签（遵从 AGENTS.md）。

- [ ] **Step 3: 构建校验**

Run: `pnpm -C frontend build`
Expected: 构建成功，无 TypeScript 错误。手动检查页面无硬编码颜色/圆角/高度/过渡时长，无 `!important`，无新第三方组件。

- [ ] **Step 4: 提交**

```bash
git add frontend/src/api.ts frontend/src/quality-page.tsx frontend/src/style.css
git commit -m "feat(ui): add cache runtime settings, bypass option, and source scopes"
```

---

## 自检清单

- Spec §11 的每条缓存规则对应 Task 1–3、Task 5 的测试或实现步骤。
- Spec §8.7 的 `UpstreamGroup`、`SourceKey` 与 §13.1 字段对应 Task 4；旧 scope 兼容测试保留。
- Spec §13.4 的规则页字段、预设规则、手动忽略缓存、结果与概览展示对应 Task 6。
- 类型名与第一份计划一致：`SampleClass`、`StoredMeasurement`、`ProbeRuntime`、`TaskStats`、`HookEffects`、`RunScope`。
- 没有占位符、未决值或未定义函数。

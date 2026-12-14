# 质量检测任务队列与订阅同步解耦设计

日期：2026-12-15
分支：`docs/quality-task-queue-design`
状态：设计待确认

## 1. 意图

当前实现中，订阅同步在 `filter_plan` 内同步探测新候选与 URL 变化频道。探测完成前不写配置。周期/手动质量检测由 `engine::run` 整轮持有 `admission_lock`。两边同时到达时会互相阻塞、重复探测，并在提交时因全局 revision 冲突整轮重试。

本设计把两条流程解耦：

- 同步只抓取、规划、提交立即部分。需要检测的候选交给队列。
- 质量检测只从队列取任务。派发器分派，worker 执行。
- 新频道与 URL 变化延迟准入。检测通过后才写入配置。
- 同一订阅源的排队任务只保留最新状态。
- 重启只补未检测的候选。已检测候选不重测。已完成源不碰。
- 质量检测支持订阅源级、订阅源分组级、订阅源频道级范围。
- 支持多 worker、检测结果缓存与规则页配置。

## 2. 目标

- 同步不等待探测。同步提交是短事务。
- 质量探测不持 `admission_lock`。提交是短事务。
- 延迟候选在判定前不进入分组。旧 URL 在判定前继续服务。
- 同源任务串行。不同源可由多 worker 并行。总探测数受全局上限约束。
- 同一订阅源的准入任务只保留最新一份。同源同类型同范围任务替换旧任务。
- 重启后只重抓带 pending 的源。已检测候选不重测。已完成源不碰。
- 全局、源、源分组、源频道范围可入队。All 任务拆成按源子任务，共享父任务预算、取消与 guard 聚合。
- 探测测量缓存进程级共享。single-flight 合并并发同 key 探测。缓存不替代周期检测，不推进检测账本。
- 缓存与 worker 参数在质量规则页「运行参数」可配。有默认值与服务端校验。

## 3. 非目标

- 不改变频道质量判定阈值、规则继承、分辨率规则、速率映射。
- 不改变同步配对、分组映射、名称规则、空清单拦截、`max_channels` 语义。
- 不持久化任务队列与正文。重启重新抓取待处理源。
- 不做多进程或多实例共享缓存和任务队列。单进程内多 worker。
- 不引入前端组件库、图标库、Tailwind。沿用 `AGENTS.md`。
- 不改变备份范围。备份不含数据库。恢复后任务重新同步。

## 4. 约束与现状

以下是设计必须遵守的现有事实。路径均为仓库相对路径。

- 订阅同步在 `src/subscription.rs::sync_locked`（约 1002 行）。流程为抓取 → 规划 → `filter_plan` → 拿 `admission_lock` → 一次 `apply`。
- 同步门控在 `src/quality/gate.rs::filter_plan`（约 523 行）。它同步探测 `new` 与 `url_changed` 候选。`select_targets`（约 108 行）把候选分为 `url_changed`、`new`、`kept`。
- `apply`（`src/subscription.rs:420`）按 `source_key` 配对。它覆盖多个阶段：建组、就地更新、移出计划外频道、移动分组、新增频道、删除空组。阶段二会无条件替换 `source_key`（约 541 行）。阶段三删除计划外且 `sync_follow` 的频道（约 528-567 行）。
- 同步提交要求整份配置 `revision` 相等（`src/subscription.rs:1058,1215`）。`mutate_admission` 每次保存配置都自增 revision（`src/state.rs:577-579`，`src/config/store.rs:118-135`）。
- 周期/手动引擎 `src/quality/engine.rs::run` 在函数入口拿 `admission_lock`，持有到探测与提交结束（约 369 行）。
- 质量结果表 `quality_results` 有 `url_hash`、`checked_at`、`next_check_at`、`action`、`rule_hash`、`run_id`。gate 写的行 `run_id` 为空（`src/quality/gate.rs:435`）。非 admitted 行会被保留期清理（`src/quality/store.rs:149-163`）。
- `SourceStatus` 由 `src/source_cache.rs::update_status` 写入 `cache/subs/status.json`（约 189-210 行）。它在 SQLite 事务之外。现有实现先克隆状态表、释放互斥锁、再落盘，存在并发丢更新窗口。
- `RunScope` 是 `All / Source(id) / Group(gid) / Channel(gid, cid)`（`src/quality/state.rs:101-107`）。`Group` 是已物化的配置分组 id。代码里的“源分组”是上游分组名，存在 `source.quality_groups`（`src/config/model.rs:1768-1770`），频道侧读 `extra["group_title"]`（`src/quality/exempt.rs:117-131`）。
- 前端质量页只挂了 `all` 与频道级入口（`frontend/src/quality-page.tsx:2080,3074`）。API 类型允许 `source` 与 `group`（`frontend/src/api.ts:307`）。
- 同步抓取的正文不写入 `SourceCache`。只有聚合源请求会写（`src/http/routes/sub.rs:214-225`）。
- `ProbeSignature` 只含部分探测参数（`src/quality/admission.rs:60-86`）。它缺 `timeout_secs`、`speed_timeout_secs`、`max_playlist_kb`、`ffprobe_timeout_secs`、`max_ffprobe_per_run`。`memo_fingerprint` 覆盖实际档位与 `max_resolution_px`（`src/quality/gate.rs:672-691`）。
- Host 缓存键不含 `max_resolution_px`（`src/quality/gate.rs:695-711`）。
- 低配目标为 1 vCPU / 128 MB（`docs/design/13-availability-and-speedtest.md`）。

## 5. 方案选择

### 5.1 写入时机

| 方案 | 做法 | 结论 |
| --- | --- | --- |
| A 延迟准入 | 同步只应用未受门控影响的部分。新候选与 URL 变化留在任务里。worker 判定通过后才写入配置。 | **采用** |
| B 先写后检 | 同步立即写入全部变更。worker 异步复检。失败再移除。 | 落选。失败的新频道和坏地址会短暂对外可见。URL 变化会先切到新地址。 |
| C 先写隐藏 | 新频道写入并标记 pending。输出层隐藏。URL 变化仍等通过再切换。 | 落选。需要把 pending 状态铺到配置与输出层。改动面大。 |

采用 A 的理由：保留“第一次检测通过才进分组”的现有语义。同步仍然不用等待探测。

### 5.2 队列形态

| 方案 | 做法 | 结论 |
| --- | --- | --- |
| A 内存队列 + SQLite 账本与待决表 | 任务与正文只在内存。`quality_ledger` 与 `quality_pending` 落 SQLite。重启只重抓带 pending 的源。 | **采用** |
| B 完整 Plan 快照 | 任务带 `Plan`。worker 直接判定并调用现有 `apply`。 | 落选。Plan 是旧配置快照。现有 `apply` 全量执行，会覆盖或删除新配置。 |
| C SQLite 任务表 + 正文文件 | 任务、generation、cursor、正文引用全部落库。 | 落选。需要任务表、租约、正文文件与清理。A 已满足“重启只补未检测”，代价只是每源一次正文抓取。 |

采用 A 的理由：

- 已检测由账本保证。重启不会重测已检测候选。
- 少一张任务表、正文文件与租约清理。
- 任务队列与正文是派生数据。上游是新状态来源。

### 5.3 执行模型

| 方案 | 做法 | 结论 |
| --- | --- | --- |
| 单派发器 + 多 worker | 派发器管队列与源锁。多个 worker 处理不同源。总探测数用全局信号量封顶。 | **采用** |
| 单 worker | 一个 worker 依次处理源任务。 | 落选。一个慢源会阻塞其他源。 |
| 同源多 worker 并行 | 同一源的任务拆给多个 worker。 | 落选。URL 变化顺序、pending 集合、guard 统计与 apply 需要串行。 |

### 5.4 缓存

| 方案 | 做法 | 结论 |
| --- | --- | --- |
| 正测量缓存 + single-flight | 缓存真实探测的测量。合并短时间内同 key 的重复探测。并发同 key 只发一次请求。 | **采用** |
| 负缓存 | 缓存失败测量，失败候选直接复用。 | v1 不采用。负缓存跨源会驱动移出与拒绝。失败重试由 pending 退避处理。 |
| Host 缓存 | 同 host 共享速率与延迟。 | 保留。修正键并保持规则级、轮次级。不写入 URL 缓存。 |

## 6. 数据模型

### 6.1 `quality_pending`

`quality_pending` 是事务性事实源。它保存每个延迟候选的身份、载荷与状态。它与配置、结果、账本在同一事务写入。

```sql
CREATE TABLE IF NOT EXISTS quality_pending (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  source_id TEXT NOT NULL,
  incarnation TEXT NOT NULL,
  generation INTEGER NOT NULL,
  kind TEXT NOT NULL,                 -- 'new' | 'url_change'
  existing_gid TEXT NOT NULL DEFAULT '',
  existing_cid TEXT NOT NULL DEFAULT '',
  existing_key TEXT NOT NULL DEFAULT '',
  existing_url_hash TEXT NOT NULL DEFAULT '',
  planned_key TEXT NOT NULL,
  candidate_fingerprint TEXT NOT NULL,
  payload TEXT NOT NULL,              -- PlannedChannel 与目标 PlannedGroup 数据
  state TEXT NOT NULL,                -- 'awaiting_probe' | 'awaiting_retry' | 'held'
  next_due INTEGER NOT NULL DEFAULT 0,
  updated_at INTEGER NOT NULL
);

CREATE UNIQUE INDEX IF NOT EXISTS quality_pending_identity
  ON quality_pending(source_id, incarnation, kind,
                     existing_gid, existing_cid, planned_key);
```

规则：

- 现有频道身份用 `existing_gid`、`existing_cid`、`existing_key`、`existing_url_hash`。它用于匹配配置里的旧频道。不要只用计划键匹配。
- 新候选没有现有身份。`existing_*` 为空。身份由 `planned_key` 确定。
- `payload` 保存 `PlannedChannel` 与目标 `PlannedGroup` 的必要字段。质量关闭或候选免检时，可以不抓取、不探测直接 flush。
- 同一源的 pending 行在同一事务整体替换：先删该源旧行，再插新行。这样新同步总是覆盖旧状态。
- 内存 pending 集合只是提交后的镜像。查找以 SQLite 为准。

### 6.2 `quality_ledger`

账本保存“真实探测过的候选”。它按候选指纹复用。缓存命中不写账本。

```sql
CREATE TABLE IF NOT EXISTS quality_ledger (
  source_id TEXT NOT NULL,
  incarnation TEXT NOT NULL,
  candidate_fingerprint TEXT NOT NULL,
  source_key TEXT NOT NULL,
  url_hash TEXT NOT NULL,
  rule_hash TEXT NOT NULL,
  probe_fingerprint TEXT NOT NULL,
  status TEXT NOT NULL,               -- measured / admitted / rejected / removed / held / removal_paused / skipped
  checked_at INTEGER NOT NULL,        -- 真实探测时间
  next_check_at INTEGER NOT NULL,     -- 下次复用或重试时间
  measurement TEXT NOT NULL,          -- 持久测量，重启后可判定
  PRIMARY KEY (source_id, incarnation, candidate_fingerprint)
);
```

`candidate_fingerprint` 的输入：

```text
SHA-256(
  "v1" || source_id || incarnation || source_key || canonical_url ||
  headers_digest || proxy_digest || rule_hash || probe_fingerprint
)
```

规则：

- `source_id` 必须在指纹或主键里。`source_key` 是源内键，会跨源重名。
- `incarnation` 必须在主键里。源删除后重建同 id 时不复用旧账本。
- `rule_hash` 与 `probe_fingerprint` 必须包含影响判定的全部输入。`probe_fingerprint` 覆盖实际档位与 `ProbeLimits`。见 §11.2。
- 账本行只在真实探测时写入。缓存命中不写账本。
- 测量行（`status=measured`）与最终 verdict 走不同事务：
  - 探测批次完成后，用短事务写测量行。它不碰配置、结果与 pending。它是崩溃恢复检查点。
  - 最终判定提交时，在同一事务写 verdict、配置、结果、pending 与源状态。
  - 不能先写最终 verdict 再 apply。测量行不是最终 verdict。
- `status = measured` 表示探测完成、判定尚未提交。重启后可以用该测量直接进入判定，不重探。`next_check_at` 从 `checked_at` 计算。
- 失败与暂停行写退避后的 `next_check_at`。不要写 0，也不要永久跳过。
- 源删除、转手工、重建时清理该源账本行。配置变化或质量关闭后残留的测量行按保留期清理。指纹包含探测输入；输入未变时复用安全，输入变化时不命中。

### 6.3 `quality_source_state`

```sql
CREATE TABLE IF NOT EXISTS quality_source_state (
  source_id TEXT PRIMARY KEY,
  incarnation TEXT NOT NULL,
  generation INTEGER NOT NULL,
  updated_at INTEGER NOT NULL
);
```

规则：

- `generation` 是源代次。它只增不减。
- 每次同步 split 提交都自增该源 `generation`，即使没有 pending 候选。这阻断 A→B→A 的旧任务写回。
- 影响该源的配置写入也自增 `generation`。受影响源的判定见 §12。
- `incarnation` 在源创建时生成。源删除后重建同 id 时换新值。旧任务因此失效。
- 不使用全局 `Config.revision` 做 worker 或同步提交的判据。其他源的提交会自增全局 revision。

### 6.4 `quality_results` 扩展

`QualityResult` 增加字段：

| 字段 | 类型 | 说明 |
| --- | --- | --- |
| `measured_at` | i64 | 真实探测时间。缓存命中时保持原值。 |
| `cached` | bool | 本次判定是否复用测量缓存。 |
| `source_generation` | u64 | 判定对应的源代次。 |

规则：

- `checked_at` 是本次判定提交时间。`measured_at` 是真实探测时间。
- 通过结果的 `next_check_at` 从 `measured_at` 计算。缓存命中不推进 `next_check_at`。
- 失败与暂停结果的 `next_check_at` 用退避时间。
- upsert 只在 `(source_generation, measured_at)` 不旧于现有行时覆盖。同秒旧结果不能覆盖新结果。
- 旧数据迁移：`measured_at = checked_at`，`cached = 0`，`source_generation = 0`。

### 6.5 内存结构

```text
QualityQueue（派发器持有）
  sources: HashMap<source_id, SourceSlot>
  manual_queue: VecDeque<Task>          -- 手动范围任务
  ready: 双端队列或轮转队列             -- admission / sweep 就绪源
  runs: HashMap<run_id, ParentRun>       -- All/周期/手动父任务

SourceSlot
  running: Option<RunningTask { task_id, generation, cancel_token, worker_id }>
  queued: Vec<Task>                      -- 按 (kind, scope) 去重
  pending_mirror: HashSet<PendingKey>    -- 提交后的只读镜像

Task
  task_id, source_id, incarnation, generation, kind, scope,
  body: Option<String>, cursor, parent_run_id

ParentRun
  run_id, scope, cancel_token, budget, guard_stats,
  children: HashMap<source_id, ChildState>, started_at

ProbeCache（AppState 进程级）
  entries: LRU<TTL>                      -- key -> CachedMeasurement
  inflight: HashMap<key, InFlightProbe>  -- single-flight 协调
  stats: hits / misses / expired / evicted / merged / bypassed
```

### 6.6 `SourceStatus` 只做展示

- `quality_pending` 与账本是事务性事实源。`SourceStatus` 不再承载 pending 标记。
- `gate_phase` 取值增加 `queued`。同步提交后写 `queued`。worker 写 `gating`、`paused`、`cancelled`、`done`。
- 同步不得用 `done` 覆盖仍在排队或探测的门控进度。
- 修复 `SourceCache::update_status` 的并发丢更新：更新与落盘在同一临界区。进度写入按节流频率执行，避免多 worker 频繁重写整张 `status.json`。

## 7. 同步流程与 apply 保持

### 7.1 同步流程

```text
fetch
  └─ 失败：写错误与 last_try，结束
parse → plan
  └─ max_channels、空清单拦截照旧
split
  ├─ 立即候选：不属于延迟候选的频道
  └─ 延迟候选：
       · 质量开启且未免检
       · 新候选（new）
       · URL 变化且 sync_follow=true（url_changed）
  └─ 质量关闭或没有延迟候选：整份计划走立即提交，不入队
apply(hold = 延迟身份)
  └─ 同一 SQLite 事务写入：
       · config（立即部分）
       · quality_results（source_removed 等）
       · quality_pending（整体替换该源旧行）
       · quality_source_state（generation + 1）
  └─ 事务内读取最新配置。源定义或受影响频道不一致就重新规划并重试。有界重试。
enqueue AdmissionTask { source_id, incarnation, generation, body }
  └─ 仅内存。status.gate_phase = "queued"
```

规则：

- 延迟的新候选不进入立即 plan。
- 延迟的 URL 变化候选留在立即 plan 中。它们不进新增、不删、不改字段、不移动、不换 `source_key`。现有旧频道保留旧 URL。
- 立即提交不要求全局 revision 相等。事务内按源定义与受影响频道校验。冲突时在同一抓取内重新规划并重试，不进入下一次退避。
- 每次 split 提交都自增源代次，即使没有延迟候选。入队任务携带该代次。
- 同步不再写 `gate_phase="done"`。门控结果由 worker 写。

### 7.2 apply 保持语义

`apply` 新增参数 `hold: &HoldSet`。`HoldSet` 按现有频道身份匹配：`existing_gid`、`existing_cid`、`existing_key`。不得只按计划键匹配。

| 阶段 | 正常行为 | 对 hold 频道的行为 |
| --- | --- | --- |
| 一：目标分组 | 解析或创建分组 | 只含延迟新候选、且目标组不存在时，不创建空组 |
| 二：就地更新 | 更新字段、替换 `source_key` | 跳过 `update_fields`。禁止 `mem::replace` 旧 `source_key` |
| 三：移出 | 删除计划外且 `sync_follow` 的频道 | 保留。不加入 `remove_keys` |
| 四：移动分组 | 按计划移动 | 跳过 |
| 五：新增 | 添加计划中的新频道 | 跳过延迟新候选 |
| 六：空组清理 | 删除空同步组 | 有 hold 频道或 pending 行的组不删除 |

规则：

- 延迟 URL 变化候选的 `source_key` 迁移由 worker 判定通过后的定向 apply 在同一事务完成。迁移同时更新账本与 pending。
- worker 使用独立的定向 apply。它只处理当前候选，不删除同源其他频道。可以复用 `build_channel`、`find_target_group`、`unique_channel_id` 与分组插入逻辑，但不能调用全量 `apply` 的删除分支。
- 定向 apply 在同一事务完成：配置变更、键迁移、`gid/cid` 回填、结果 upsert、账本 verdict、pending 清理。
- 为阶段一至六分别添加 hold 回归测试。

## 8. 任务调度与执行

### 8.1 派发器与源状态机

- 单派发器持有队列与 `running` 表。派发器不探测。
- 每源状态为 `running + queued`。派发器只派发没有 `running` 的源。worker 不在源锁上阻塞等待。
- `queued` 按任务键去重：
  - 准入任务：键为 `(source_id, admission)`。同源新同步替换旧准入任务。
  - 检测任务：键为 `(source_id, detect, scope_kind, scope_value, run_id)`。同键替换。
  - 准入任务与检测任务互不替换。不同父运行、不同范围的检测任务互不替换。
- 父运行串行：
  - 同一时刻只允许一个巡查/手动检测父运行处于活动状态。
  - 新到的检测请求排队。同范围、同类型的排队请求替换旧请求。
  - 运行中的周期父运行不被手动请求抢占。队列中的手动父运行优先于排队中的周期父运行。
  - 子任务只在父运行激活时创建。父运行携带独立取消令牌。取消只作用于该父运行的子任务。准入任务不受手动取消影响。
  - 父运行的全部子任务进入终态（完成、丢弃、取消）后，父运行才结束。周期父运行只在结束时写 `last_run_at` 与 `next_run_at`。
  - 现有 `run_now` 的 Busy 语义改为排队。手动请求不再因已有运行而报 Busy。
- 优先级：手动 > 准入 > 巡查。就绪队列按源轮转。维护任务设置老化阈值，防止重源长期占住 worker。
- 同源任务串行。任务携带取消令牌。新任务替换旧任务时，派发器取消旧任务。旧任务在下一个探测边界检查令牌。
- 派发器派发时记录 `task_id` 与 `generation`。worker 回写结果与剩余分片时做 CAS 校验。槽已被替换就不写回。
- 替换严格按 generation 与源实例判断。旧任务的账本测量可以保留。配置、结果与 pending 变更不得提交。
- 源删除、停用、模式切换、质量关闭时，派发器清空该源槽并取消运行中任务。

### 8.2 worker 池与并发上限

- `quality.worker_count` 默认 2，范围 1–8。有效 worker 数 = `min(worker_count, max(1, concurrency))`。
- `quality.concurrency` 改为**所有 worker 合计**的同时探测数。语义从“单轮并发”改为“全局并发”。规则页提示同步修改。
- 进程级共享探测门：
  - 全局探测信号量：容量 `quality.concurrency`。
  - 采样内存信号量：沿用 `capture_permits` 与 8 MiB 上限。
  - ffprobe 信号量：容量 `quality.probe_concurrency`。
  - ffprobe 计数与预算、流量预算、时限、频道上限按**任务组**共享：
    - All、周期、手动任务有父任务。父任务持有预算与计数，子任务共享。
    - 独立准入任务以该任务为任务组。
- worker 循环：
  - 领取源任务。
  - 分批探测。每个探测前检查取消令牌、时限、预算。
  - 每批只写账本测量（`status=measured`）。测量行用独立短事务提交。它不写配置、结果、pending 结论。
  - 全部 URL 变化候选与已选新候选处理完，或达到预算/时限/上限后，进入判定。
  - 判定后的 verdict、配置、结果、pending 与源状态用单事务提交。
  - 剩余候选放回同源槽。CAS 校验槽仍属于本任务且代次未变。
- worker 监督：
  - 用 JoinSet 或等价机制捕获 worker panic。worker 退出后重建，直到恢复 `worker_count`。
  - 单任务设置软预算 `gate_time_budget_secs` 与硬上限。硬上限在超时后取消任务、保留 pending、重排剩余。
  - 探测本身有 `timeout_secs` 与 `speed_timeout_secs`。任务硬上限只兜底。
- 状态进度写入节流。见 §6.6。

### 8.3 worker 任务生命周期

```text
QUEUED
  │ 派发
  ▼
PROBING         只写账本测量
  │ 取消/替换 → SUPERSEDED：丢配置/结果，保留账本测量，pending 不变
  │ 预算/时限/上限 → 进入判定（按已测子集）
  ▼
DECIDING        guard 判定（整源或父任务）
  ▼
COMMITTING      单事务：复核 → 定向 apply → 结果/账本/pending
  │
  ├─ 完成 → DONE
  ├─ 截断 → 剩余 pending 保留/重排
  ├─ guard / probe_error → PAUSED：pending 保留为 held 或重试
  └─ 源删除/停用/质量关闭 → DROPPED（质量关闭先 flush）
```

### 8.4 guard 聚合

- guard 在每个任务范围上聚合，不在分片上提交。
- 独立准入任务：以该源任务为单位聚合。
- 周期/手动 All：父任务聚合所有子任务的样本。子任务只探测与写账本测量。父任务算出 guard 后，再让各源用短事务提交成员变更。
- 周期/手动 Source、配置 Group、源分组、源频道：按该范围的任务聚合。
- 统计口径：
  - `tested` 与 `removals` 只按真实探测样本计。缓存复用的样本不计入移出数。缓存命中不得单独触发移出。
  - `probe_error` 不计入 `tested`，不触发移出。
  - 去重：同 URL 同身份的重复测量只计一次样本。
- 阈值：沿用 `guard_enabled`、`max_remove_ratio`、`min_remove_count` 与 `base_channels` 自适应阈值。
- guard 触发时：
  - 不提交任何成员变更。
  - URL 变化失败的频道保留旧 URL，记录 `removal_paused`，pending 保持 `held`。
  - 已通过的新候选不新增，记录 `held`，pending 保持 `held`。
  - 通过且原本会保留的频道不变。
- 截断：按已测子集计算 guard。未测候选保留 pending，按重试安排后续处理。不得把未测候选当成失败或移出。
- All 子任务被新同步替换：该源样本从父任务 guard 统计剔除。该源由新的准入任务处理。

### 8.5 pending 状态机与重试

状态：

- `awaiting_probe`：等待探测。
- `awaiting_retry`：已判定失败或探测错误，等待下次重试。
- `held`：guard 暂停或安全阀触发，成员不变。

转移：

| 候选 | 探测结果 | 动作 | pending |
| --- | --- | --- | --- |
| 新候选 | 通过 | 新增频道，写 admitted | 清理 |
| 新候选 | 判定失败 | 不新增，写 rejected | `awaiting_retry`，写退避 `next_due` |
| 新候选 | `probe_error` | 不新增，不拒绝，写 skipped | `awaiting_retry`，写退避 |
| URL 变化 | 通过 | 更新 URL 与上游字段，迁移键，写 admitted | 清理 |
| URL 变化 | 判定失败 | 移出频道，写 removed | 清理 |
| URL 变化 | `probe_error` | 保留旧 URL，不移出，写 skipped | `awaiting_retry` |
| URL 变化 | guard 触发（失败） | 保留旧 URL，写 removal_paused | `held` |
| 新候选 | guard 触发（通过） | 不新增，写 held | `held` |

规则：

- 退避沿用 `subscription::backoff_secs`：60 秒起，按 2 倍递增，上限 1 小时。`next_due` 写入 pending 与账本 `next_check_at`。
- 重试由下一次同步或 §8.9 到期扫描触发。同步或扫描构造任务时，worker 先查账本与 pending：
  - 账本指纹匹配且 `next_check_at > now` → 不探测，复用测量或判定。
  - `next_check_at <= now` → 再探测。
- `held` 退出：`next_due` 到期后由 §8.9 扫描重试；该源下一次同步替换 pending 行并重新入队；配置变更钩子把受影响行 `next_due` 设为当前时间。
- URL 变化失败按当前语义移出频道。`probe_error` 与 guard 暂停不移出。若产品以后要改为“保留旧 URL”，只改这一行转移与对应结果动作，不改队列与事务模型。
- 质量关闭或候选变为免检：无探测 flush。新候选直接新增；URL 变化直接更新。清理 pending。不写账本。
- 源删除、停用、模式切出 sync、`sync_follow=false`、频道删除：清理 pending，取消任务。
- 所有转移的最终 verdict、配置、结果、pending 与源状态在同一事务完成。探测测量行按 §6.2 用独立短事务提交。

### 8.6 提交复核

worker 提交在 `admission_lock` 内的 SQLite 事务中读取**最新**配置。逐候选复核：

- 源存在、`enabled=true`、`mode=="sync"`。
- `quality.enabled=true`。
- 候选未命中免检（源、源分组、源频道、配置分组、频道）。
- 当前有效规则与探测签名指纹与探测时一致。
- `generation` 与 `incarnation` 一致。
- `sync_follow=true`。
- URL 变化候选：现有频道仍存在，`gid/cid` 一致，`source_key` 等于任务记录的旧键，当前 URL hash 等于旧 URL hash。
- 新候选：同 `source_key` 的频道不存在。若已存在，视为已应用或跳过。

任一不符：丢弃该候选判定。不写配置、结果、账本。保留 pending（若源仍有效）或按其变化清理。

提交事务包含：

- 定向 apply（新增、更新、移出、键迁移）。
- `gid/cid` 回填。
- 结果 upsert（带 `source_generation`、`measured_at`、`cached`）。
- 账本 verdict 与测量。
- pending 状态更新或清理。
- 旧键结果的迁移或删除。

### 8.7 范围

范围类型必须互斥并带来源限定：

| 范围 | 表达 | 说明 |
| --- | --- | --- |
| 订阅源 | `Source { source_id }` | 包含该源已物化频道与 pending 候选 |
| 订阅源分组 | `UpstreamGroup { source_id, name }` | 上游分组名。不是配置分组 |
| 订阅源频道 | `SourceKey { source_id, source_key }` | 用稳定键定位。pending 新频道也可定位 |
| 配置分组 | `Group { gid }` | 保留现有语义 |
| 配置频道 | `Channel { gid, cid }` | 保留现有语义 |
| 全部 | `All` | 拆成按源子任务与手动频道任务 |

规则：

- 源分组匹配：已物化频道读 `extra["group_title"]`。pending 候选取 `payload.source_group`。不要依赖 `Group.source_group`。
- 源频道匹配：先查当前 `source_key`。再查 pending 的 `existing_key` 与 `planned_key` 及迁移映射。
- 跨源范围拆成按源子任务。父任务汇总统计、取消与 guard。手动频道任务按独立串行键处理。
- 同源范围任务与全源任务按 §8.1 的键规则共存。范围任务不顶掉准入任务。
- 现有 API 的 `group` 仍是配置分组。新增范围用新字段或新枚举值，保持旧请求兼容。

### 8.8 工作项来源

每个任务先构造工作项（`WorkItem`）。工作项有两类：物化频道与 pending 候选。

| 任务 | 工作项 |
| --- | --- |
| 准入（同步触发） | 该源全部 pending 行。用任务正文重新规划 |
| 重试（扫描触发） | 该源到期 pending 行。用 pending payload，不抓取 |
| 检测（周期/手动范围） | 范围内到期物化频道 + 范围内到期 pending 行 |
| All 子任务 | 该源的两类工作项都包含 |

规则：

- 物化频道若有同身份的 pending `url_change` 行，检测任务跳过旧 URL 频道。它只处理 pending 行里的新 URL 候选。
- 物化频道若有其他 pending 行仍在等待，检测任务按 pending 行处理，不按旧频道处理。
- 所有真实探测都写账本。准入与检测共用 §8.5 的 pending 转移表。
- 检测任务对物化频道也写账本（含 verdict），供重启跳过与缓存校验。
- 检测任务不修改准入任务。检测任务命中 pending 行时，仍按 §8.5 的转移清理或更新 pending。
- 迁移期保留旧 engine 时，它必须跳过所有 pending 身份：pending `url_change` 的旧 URL 频道与 pending 新候选。pending 候选只由队列处理。目标形态是全部检测入队。

### 8.9 待决到期扫描

- 质量调度循环每 30 秒扫描 `quality_pending`。条件：`state` 为 `awaiting_probe`、`awaiting_retry` 或 `held`，且 `next_due <= now`。
- 按源分组。为每个源入队一个重试任务（`kind=admission`，工作项来自 pending payload，不抓取）。
- 若该源已有更新代次的同步准入任务，重试任务不替换它。去重按 §8.1。
- 到期扫描不拿 `sync_lock`。它不抓取正文。
- 扫描间隔 30 秒。任务并发与优先级由派发器管理。
- 同步正在运行同一源时，扫描器可以先处理旧 pending。同步提交后自增 generation 并替换 pending 行。旧任务在提交复核时被丢弃。新同步任务接管新状态。
- 配置变更让任务失效时，钩子把受影响 pending 行的 `next_due` 设为当前时间并唤醒派发器。扫描器随后重新发起探测。
- 源删除、停用、模式切出 sync、质量关闭时，钩子清理 pending。扫描器不会重建任务。

## 9. 重启恢复

启动顺序：

1. 打开数据库，加载配置、结果、pending、账本、源状态。
2. 启动派发器与 worker。
3. 启动恢复流程。再启动正常同步与质量调度。

恢复流程：

```text
读 quality_pending 的源集合
  ├─ 源不存在 / 停用 / mode != sync / 质量关闭 / 全部免检
  │    ├─ 质量关闭或免检：用 pending payload 无探测 flush
  │    └─ 源删除或失活：清理 pending 与账本
  └─ 其他源：立即重新同步
       ├─ 不受 last_try / 正常间隔 / 退避限制
       ├─ fetch → plan → split → 立即提交（同事务替换 pending、bump generation）
       ├─ 入队 AdmissionTask
       └─ fetch 失败：保留 pending，写恢复重试退避，不丢标记
```

worker 跳过规则：

- 候选指纹匹配账本，且 `next_check_at > now` → 不探测。用账本测量进入判定。若判定已通过且配置未应用，补应用；若已应用，清理 pending。
- 账本 `status=measured` 且 `next_check_at > now` → 不探测。用测量判定并提交。
- 账本存在但 `next_check_at <= now`，或无记录 → 探测。
- 不被 pending 引用的账本条目按保留期清理。查询必须同时校验当前配置指纹。
- 已完成源没有 pending 行。启动不抓取、不探测。周期任务按 `next_check_at` 决定是否检查。
- 不恢复内存测量缓存。缓存是重复探测优化，不是检测事实源。

恢复流程启动后，§8.9 的到期扫描继续处理未完成 pending。恢复同步与扫描器共用派发器与源锁。

崩溃窗口：

| 崩溃点 | 恢复结果 |
| --- | --- |
| 立即提交后、入队前 | pending 与配置同事务已提交。启动恢复重抓并重建任务 |
| 探测批次后、判定前 | 账本有测量且 `next_check_at > now`。恢复不重探，直接判定 |
| 判定提交前 | 配置、结果、pending 未变。账本测量可复用。pending 保留 |
| 判定提交后 | 全部已提交。pending 已清理或进入重试 |

账本治理：

- 账本按 `(source_id, incarnation, candidate_fingerprint)` 增长。按保留期或按源保留当前 `(source_key)` 的最新指纹裁剪。
- 源删除、转手工、停用、免检变化或源重建时清理对应行。
- pending 仍引用的账本行不得删除。

`last_try` 与恢复：

- 正常同步仍在抓取开始时写 `last_try`，用于常规间隔与退避。
- 恢复流程使用独立恢复标记。它不被持久化的 `last_try` 推迟。恢复重试有独立退避。

## 10. 配置与默认值

新字段放全局 `[quality]`。不要放 `QualityRules`、`QualityOverride` 或 `EffectiveRules`。这些字段是运行参数，不是频道判定规则。

| 字段 | 默认 | 范围 | 说明 |
| --- | --- | --- | --- |
| `quality.worker_count` | 2 | 1–8 | 同时处理的源任务数。有效值不超过 `concurrency` |
| `quality.concurrency` | 2 | 1–32 | **所有 worker 合计**的同时探测数。语义变更 |
| `quality.probe_cache_enabled` | true | — | 检测测量缓存总开关 |
| `quality.probe_cache_ttl_secs` | 120 | 0–600，且 `< interval_hours * 3600` | 正缓存窗口。0 = 关闭 |
| `quality.probe_cache_max_entries` | 2048 | 16–16384 | LRU 条目上限。按 128 MB 目标收紧 |
| `quality.probe_cache_negative_ttl_secs` | 0 | 0–min(ttl, 300) | v1 保留字段，默认 0，不在规则页开放 |

规则：

- 服务端 `validate_quality` 校验所有字段。读取与保存都校验。前端 `min/max` 只是提示。
- 默认开启缓存的前提：§11 的全部修复同时实现并通过测试。若分期上线，首期默认 `false`。
- 规则页放「运行参数」卡片。位置紧跟“校验并发”。
  - 工作线程：提示“同时处理的源任务数。总探测数仍由校验并发封顶。”
  - 校验并发：提示改为“所有 worker 合计的同时探测数”。
  - 检测缓存：开关、成功缓存（秒）、最大条目。提示“只合并短时间内重复的探测，不替代定期检测。缓存只在内存。”
- 场景预设不改缓存配置，除非预设明确包含它们。
- 配置快照：缓存策略每次从当前配置快照读取。运行中修改立即生效。`max_entries` 调小立即裁剪。
- 手动“立即检测”请求增加显式 `bypass_cache` 标记。绕过读取并写入/失效对应 key。
- 状态接口增加缓存统计：条目数、正/负命中、过期、驱逐、single-flight 合并、手动绕过。
- 结果接口增加 `measured_at` 与 `cached`。运行摘要分开统计真实探测数与复用数。

## 11. 缓存设计

### 11.1 分层

| 层 | 生命周期 | 职责 |
| --- | --- | --- |
| 运行内去重 | 单任务/单父任务 | 同任务内相同 key 只探测一次 |
| `ProbeCache` | 进程 | 跨任务、跨 worker 的测量复用。LRU + TTL |
| single-flight | 进程 | 并发同 key 只发一次网络请求 |
| Host 缓存 | 规则级、轮次级 | 同 host 速率/延迟共享。保持独立 |

- 用进程级 `ProbeCache` 替换现有单轮 `RunMemo`。现有 `RunMemo` 无 TTL、无 single-flight、无统计、无跨 worker 共享。
- 保留一个薄的运行上下文：配置快照、实际探测签名、手动 bypass、运行内去重。
- 不持久化 `ProbeCache`。重启恢复由账本与 pending 负责。

### 11.2 key

缓存 key 使用带版本号与域分隔的规范化序列化，再做 SHA-256。至少 128 位。不要用 `DefaultHasher`。

key 输入：

- 规范化 URL：与 `clean_url` 同一套规则。修掉 `$` 截断问题。只去掉尾部描述符与片段。不剥离鉴权查询参数。
- 实际生效档位与能力：规则自动提升、DASH 降级后的最终档位。
- 有效 `max_resolution_px`。
- 全部影响测量的探测参数：`timeout_secs`、`speed_timeout_secs`、`max_playlist_kb`、采样字节、采样时长、采样段数、ffprobe 开关、ffprobe 就绪状态、ffprobe 采样、门槛、超时、每轮上限。
- 实际发送的 headers：校验并规范化名称与顺序。不改变值。
- 有效代理身份：与实际客户端构造同源。无效代理回退直连时按直连身份处理。
- 解析脚本场景：若按配置 URL 建 key，加入解析脚本、参数与配置 URL。否则按解析后 URL 建 key。不要把不同频道误共享。

规则：

- key 保留实际档位。**禁止跨档复用**。Full 不能服务 Reachability 或 Playlist。
- 现有 `memo_fingerprint` 覆盖 URL、headers、代理、实际档位、`max_resolution_px`。新 key 不得退步。
- 运行内只读一次 `ffprobe_ready` 并传给所有探测。运行级签名与逐候选探测保持一致。
- 为每个输入字段添加 key 变化测试。

### 11.3 值与命中语义

缓存值：

```text
CachedMeasurement {
  measurement: Measurement,
  mode: 实际档位,
  measured_at: 真实探测时间,
  cached: true,
}
```

- 只缓存真实探测的测量。`probe_error` 永不入缓存。single-flight 可以共享在途结果。
- v1 不做负缓存。失败候选的重试由 pending 的 `awaiting_retry` 与退避控制。
- 命中条件：key 完全一致，且 `now - measured_at < probe_cache_ttl_secs`。TTL 用单调时钟计算。
- 命中后用当前规则重新判定：
  - 判定通过：使用缓存测量，标记 `cached=true`。
  - 判定失败（不可达、速率、延迟、分辨率等）：丢弃命中，立即做真实探测。真实探测结果写入账本并计入 guard 样本。缓存测量不得直接产生移出或拒绝。
  - 失败测量可以留在缓存中。它不能用于失败判定，只能在更宽松规则下用于通过判定。
- 命中不写账本，不改 `first_fail_at`，不推进 `next_check_at`。
- 若命中用于满足一次到期检查：`next_check_at` 从 `measured_at + interval_hours` 计算。不得从 `now` 计算。
- 结果行写 `measured_at` 与 `cached=true`。`checked_at` 是判定提交时间。
- 缓存复用的通过样本不计入 guard 的 `tested`/`removals`。移出判定必须使用真实探测。
- 手动 `bypass_cache`：跳过读取，执行真实探测，然后写入或失效对应 key。

### 11.4 single-flight

状态机：

```text
查 key
  ├─ 命中 LRU 且未过期 → 返回
  ├─ 在途 → 注册等待者，等待结果或取消
  └─ 未命中 → 成为 leader，插入在途表，释放锁后探测
```

规则：

- 锁内原子完成“命中 / 加入在途 / 注册等待”。锁外 await。禁止持锁跨 await。
- leader 使用 RAII Guard。完成、错误、取消、panic drop 时都移除在途条目并通知等待者。
- 等待者用 `select!` 监听结果、取消与超时。等待者不获取探测许可。
- leader 没有产出结果（取消/错误）时，提升一个等待者重新探测，或让等待者各自返回取消。
- 在途表单独设容量上限。等待者不依赖 LRU 条目存活。结果直接从 leader 传递。
- LRU 使用短临界区或分片。命中更新访问顺序。写入时清理过期条目。`max_entries` 限制条目。错误文本截断到固定上限。
- 统计命中、未命中、过期、驱逐、single-flight 合并、手动绕过。在途合并算合并，不算命中。

### 11.5 安全与错误文本

- key 用 SHA-256 或带随机盐的 keyed hash。至少 128 位。加版本与域前缀。
- 规范化序列化保留鉴权身份。不要为了命中率剥离 Authorization、Cookie 或 URL token。
- 缓存值不保存完整错误文本。只保存错误类别、HTTP 状态码与截断的错误摘要。去掉 URL 与 userinfo。
- 日志只输出不可逆 key 标识。不输出原 URL 与请求头。
- 不同代理、不同请求头、不同鉴权身份不得共享测量。

### 11.6 Host 缓存

- Host 键加入 `max_resolution_px` 与影响探测行为的规则字段。
- Host 缓存保持规则级、轮次级。不跨运行持久化。
- 不要把经过 Host 合并的测量写入 URL key 的 `ProbeCache`。`host_cache=false` 的频道不能拿到借来的速率。
- Host 键使用与主缓存相同的哈希与身份规范化。
- Host 缓存与 `ProbeCache` 都不占用或跨 await 持有 ffprobe/capture 许可。

### 11.7 配置变更与失效

- 关闭缓存或质量开关：清空缓存或递增缓存代号。重新开启不复活旧条目。
- 修改超时、ffprobe 超时、采样参数：这些字段进入探测签名与 `rule_hash` 版本。旧条目自然不命中。
- `max_entries` 调小：立即裁剪。
- 源删除：清理该源相关缓存条目（若 key 不含 source，按 URL/身份无法精确清理时清空或按代号失效）。负缓存已移除，正缓存风险有限；精确清理按候选指纹记录可选。
- 手动 bypass：见 §11.3。

## 12. 配置变更、质量关闭与源生命周期

所有配置写路径都要走统一收尾钩子。路径包括：

- `PUT /api/panel/config`（`src/http/routes/panel.rs`）。
- 源、分组、频道路由（`src/http/routes/playlist.rs`、`groups.rs`、`subs.rs`）。
- 导入与覆盖。
- 备份恢复 `replace_config`。
- `reload` 与 CLI 触发的重载。

收尾钩子在配置保存事务内读取变更前后的配置，计算受影响源（`affected_sources`），并执行：

- 受影响源 `generation + 1`。
- 新增源生成 `incarnation`。删除源清理 `quality_pending`、`quality_ledger`、`quality_source_state`。
- 源删除、停用、模式切出 sync、`detach`、`sync_follow=false`、频道删除：清理对应 pending，取消该源任务。
- 质量全局关闭，或候选命中免检：用 pending payload 无探测 flush，清理 pending。
- 其他影响源规则、请求头、代理、分组映射、频道 URL 的编辑：自增 generation，让旧任务在提交复核时失效。
- 全局质量规则、探测参数、调度参数变化：自增所有源 generation。

锁顺序：

- `admission_lock → write_lock → SQLite 事务`。
- 收尾钩子需要与 worker 提交串行。配置写路径在影响质量时先拿 `admission_lock`。
- 不允许反向获取。

质量开关：

- 关闭：拿 `admission_lock`，自增受影响源 generation，取消任务，清空队列，pending 无探测 flush。之后同步直接应用全量计划，不入队。定时/准入任务不探测。
- 手动任务：质量关闭时是否继续“只测量”沿用现有 `measure_only` 行为。若产品要求关闭时丢弃手动任务，在队列入口直接丢弃。
- 开启：无需批量入队。下一次同步与周期巡查按 `next_check_at` 处理。无结果行的频道在下次巡查到期。

源同 id 重建：新 `incarnation` 让旧任务与旧账本失效。启动恢复跳过不存在、停用、非 sync 的源。

## 13. 接口与界面

后端接口：

- 质量状态接口增加队列视图：排队数、运行中的源任务、父任务进度、聚合统计。
- 增加缓存统计字段。
- 运行状态从单一 `RunState` 改为父运行注册表。手动/周期 All 拆分后共享 `run_id`，子任务汇总。只有父任务全部子项终态才置 `finished` 并写 `last_run_at`/`next_run_at`。
- 同一时刻只允许一个活动巡查/手动父运行。新检测请求排队。同范围、同类型的排队请求替换旧请求。现有 `run_now` 的 Busy 改为排队。
- 检测子任务键包含 `run_id`。子任务只在父运行激活时创建。
- 取消按任务取消令牌执行。手动取消只作用于该父运行的子任务，不误取消无关的准入任务。
- 结果接口增加 `measured_at`、`cached`。
- 范围请求支持 `Source`、`UpstreamGroup`、`SourceKey`。旧 `group`/`channel` 保持兼容。
- 手动检测请求增加 `bypass_cache`。

前端：

- 质量规则页「运行参数」增加工作线程、检测缓存字段。更新校验并发提示。
- 规则页与来源页增加订阅源、源分组、源频道范围入口。
- 结果页显示缓存复用与真实测量时间。
- 来源页显示 `queued`、`gating`、`paused`、`done` 与队列进度。
- 概览页显示运行中任务与缓存统计。
- 沿用现有自研组件与设计令牌。不新增组件库。

## 14. 迁移与兼容

- 新表用幂等 `CREATE TABLE IF NOT EXISTS` 加入 `src/db.rs::init_schema`。
- `quality_results` 加列采用增量迁移。旧行默认 `measured_at = checked_at`、`cached = 0`、`source_generation = 0`。
- `QualityCfg` 新字段用 serde 默认值。旧配置无需手工迁移。
- 旧 `RunScope` 请求继续可用。新范围使用新字段或新枚举值。
- 现有 `engine` 的周期/手动入口迁入队列。迁移完成前，若暂时保留 engine，必须先改成只在提交段持 `admission_lock`，并让它跳过所有 pending 身份：pending `url_change` 的旧 URL 频道与 pending 新候选。目标形态是质量检测只从队列取任务。
- 建议实现分期：
  1. 表结构、账本、pending、源代次、apply keep/hold、提交复核、统一配置收尾、结果字段。
  2. 队列、派发器、worker、pending 状态机、待决到期扫描、All 父子任务与 guard 聚合、重启恢复、周期/手动入队。
  3. `ProbeCache`、single-flight、配置与统计、手动 bypass。
  4. 三级范围、前端入口与页面展示。

## 15. 测试边界

必须覆盖：

- apply 六阶段 hold：不删除、不更新、不移动、不新增、不换键、不删空组。
- pending 身份：重复键 URL 后缀变化、键迁移、旧 `source_key` 与计划键不同。
- guard：单源分片聚合、All 父任务聚合、截断子集、`probe_error`、缓存样本不计入移出、通过的新候选被 held。
- 提交复核：质量关闭、源切 aggregate、规则变化、豁免变化、`sync_follow=false`、URL A→B→A、面板编辑、源删除重建。
- 事务与崩溃窗口：立即提交后崩溃、探测后判定前崩溃、判定提交前崩溃、提交后崩溃。
- 重启恢复：只重抓 pending 源、账本跳过已检测、失败重试、已完成源不碰、质量关闭 flush、同 id 重建。
- 队列：同源同类型替换、不同范围共存、All 父子任务、`last_run_at` 等全部子任务终态、取消、worker panic、超时、CAS 回写、公平轮转。
- 巡查与同步撞车：pending 频道被跳过、旧结果不覆盖新结果、过期结果丢弃。
- 范围：源、上游源分组、source_key、配置分组、频道、All 拆源；键迁移映射。
- 缓存：每个 key 输入变化、实际档位不跨档、URL `$`、headers 顺序与大小写、代理身份、解析脚本、TTL 与周期、命中不推账本、`probe_error` 不入缓存、single-flight 取消与 panic、LRU 驱逐与并发、手动 bypass、质量关闭/源删除失效、Host 缓存 `max_resolution_px`。
- 配置校验：所有新字段范围、`ttl < interval * 3600`、服务端读写校验、预设不重置缓存。
- 工作项：检测任务包含到期 pending 新候选与 URL 变化新 URL，跳过 pending 旧 URL 频道；准入与检测共用账本与转移表。
- 到期扫描：`next_due` 到期入队、`held` 退出、配置变更重置 `next_due`、同步任务优先于重试任务。
- 缓存失败命中：命中判定失败时绕过缓存做真实探测并计入 guard；通过命中标记 `cached`；失败测量可用于更宽松规则。
- 父运行：最多一个活动检测父运行；手动请求排队与替换；子任务键含 `run_id`；取消只作用于子任务；`last_run_at` 等全部子任务终态。
- 账本事务：测量行独立短事务；最终 verdict 与配置、结果、pending 同事务；同 id 重建按 `incarnation` 隔离。

## 16. 对抗评审吸收

队列/多 worker 评审（结论：需修改）的阻断项：

| 评审项 | 吸收位置 |
| --- | --- |
| pending 身份与旧 `source_key` 脱节 | §6.1、§7.2 |
| apply hold 覆盖全部阶段 | §7.2 |
| guard 分片/多 worker 失效 | §8.4 |
| 提交复核缺 mode/质量/规则/豁免/generation | §8.6、§12 |
| pending 必须进 SQLite 同事务 | §6.1、§7.1、§12 |
| 每源任务队列、All 父子任务、`last_run_at` | §8.1、§13 |
| pending 生命周期与重试 | §8.5 |
| 巡查、移出、结果复核读 pending | §8.4、§8.6 |
| worker 取消、panic、超时、CAS、公平 | §8.2 |
| 父 RunState 注册表 | §8.1、§13 |
| 启动恢复与账本清理 | §9 |
| 统一配置变更钩子与同 id 重建 | §12 |

缓存评审的严重项：

| 评审项 | 吸收位置 |
| --- | --- |
| 负缓存跨源驱动移出与拒绝 | §11.3（v1 不做负缓存，`probe_error` 不入缓存） |
| 命中被当作已检测 | §6.2、§6.4、§11.3 |
| key 覆盖不全 | §11.2 |
| Full 跨档复用改变语义 | §11.2（禁止跨档） |
| 64 位哈希、错误文本、代理身份 | §11.5 |
| Host 缓存键与混用 | §11.6 |
| single-flight 状态机 | §11.4 |
| TTL 与周期、配置读时生效 | §10、§11.3、§11.7 |
| 重启与账本、source_id 指纹 | §6.2、§9、§11.3 |
| 手动 bypass、质量关闭、源删除 | §10、§11.3、§11.7、§12 |
| 默认值、配置位置、校验、统计 | §10、§13 |

Builder 审查澄清：

| 审查问题 | 吸收位置 |
| --- | --- |
| 检测任务与 pending 候选的关系 | §8.8 |
| 到期任务由谁触发 | §8.9 |
| 缓存命中给出失败判定 | §11.3 |
| 多个父运行与去重键冲突 | §8.1、§13 |
| 账本 `status=measured` 的事务边界 | §6.2、§8.2、§9 |

## 17. 待确认

- URL 变化判定失败时，默认按现有语义移出频道。若产品希望保留旧 URL 等下一次巡查，只调整 §8.5 该行与结果动作。`probe_error` 与 guard 暂停已经保留旧 URL。
- 质量关闭时，手动“只测量”是否继续执行。默认沿用现有 `measure_only`。定时与准入任务不探测。
- All 的 guard 采用父任务全局聚合，保持现有全局语义。若改成按源 guard，需要同步调整提示与测试。
- 检测缓存默认开启的前提是 §11 的修复全部实现并通过测试。若分期上线，首期默认关闭。

## 18. 参考

- `docs/design/11-subscription-sync.md`
- `docs/design/13-availability-and-speedtest.md`
- `docs/design/14-quality-admission-product.md`
- `docs/design/15-quality-admission-function.md`
- `docs/design/16-quality-admission-system.md`
- `src/subscription.rs`：`sync_locked`、`plan`、`apply`、`pair_source_channels`
- `src/quality/gate.rs`：`select_targets`、`filter_plan`、`decide`、`RunMemo`
- `src/quality/engine.rs`：`run`、`due_targets`、`decide`
- `src/quality/state.rs`：`RunState`、`RunScope`
- `src/state.rs`：`mutate_admission`、`commit_quality_results`、`AppState`
- `src/source_cache.rs`：`SourceCache::update_status`
- `docs/superpowers/specs/2026-12-12-quality-exemption-address-key-design.md`

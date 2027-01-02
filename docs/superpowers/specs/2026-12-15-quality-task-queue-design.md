# 质量检测任务队列与订阅同步解耦设计

日期：2026-12-15
分支：`docs/quality-task-queue-design`
状态：设计待确认（第二轮对抗评审已吸收）

## 1. 意图

当前实现中，订阅同步在 `filter_plan` 内同步探测新候选与 URL 变化频道。探测完成前不写配置。周期/手动质量检测由 `engine::run` 整轮持有 `admission_lock`。两边同时到达时会互相阻塞、重复探测，并在提交时因全局 revision 冲突整轮重试。

本设计把两条流程解耦：

- 同步只抓取、规划、提交立即部分。需要检测的候选交给队列。
- 质量检测只从队列取任务。派发器分派，worker 执行。
- 新频道与 URL 变化延迟准入。检测通过后才写入配置。
- 同一订阅源的同步准入任务只保留最新一份。
- 重启只补未检测的候选。已检测候选不重测。已完成源不碰。
- 质量检测支持订阅源级、订阅源分组级、订阅源频道级范围。
- 支持多 worker、检测结果缓存与规则页配置。
- 配置变更、质量关闭、免检、源生命周期与队列状态在同一事务内联动。

## 2. 目标

- 同步不等待探测。同步提交是短事务。
- 质量探测不持 `admission_lock`。提交是短事务。
- 延迟候选在判定前不进入分组。旧 URL 在判定前继续服务。
- 同源任务串行。不同源可由多 worker 并行。总探测数受全局上限约束。单源任务内可并发探测。
- 同一订阅源的新同步替换旧同步准入任务。重试任务不替换同步准入任务。
- 重启后只重抓带 pending 的源。已检测候选不重测。已完成源不碰。崩溃前已落的测量可直接复用。
- 全局、源、源分组、源频道范围可入队。All 任务拆成按源子任务，共享父任务预算、取消与 guard 聚合。
- guard 在任务/父任务范围聚合后再提交成员变更。缓存或 Host 复用不得直接触发移出或拒绝。
- 探测测量缓存进程级共享。single-flight 合并并发同 key 探测。缓存不替代周期检测，不推进检测账本。
- 缓存与 worker 参数在质量规则页「运行参数」可配。有默认值与服务端校验。
- 配置写路径统一收尾。回滚开关可退回旧的同步门控路径。

## 3. 非目标

- 不改变频道质量判定阈值、规则继承、分辨率规则、速率映射。
- 不改变同步配对、分组映射、名称规则、空清单拦截、`max_channels` 语义。
- 不持久化任务队列与正文。重启重新抓取待处理源。任务正文不落 SQLite。
- 不做多进程或多实例共享缓存和任务队列。单进程内多 worker。
- v1 不做负缓存。
- 不引入前端组件库、图标库、Tailwind。沿用 `AGENTS.md`。
- 不改变备份范围。备份不含数据库。恢复配置后按 §12 重建源状态。

## 4. 约束与现状

以下是设计必须遵守的现有事实。路径均为仓库相对路径。

- 订阅同步在 `src/subscription.rs::sync_locked`（约 1002 行）。流程为抓取 → 规划 → `filter_plan` → 拿 `admission_lock` → 一次 `apply`。
- 同步门控在 `src/quality/gate.rs::filter_plan`（约 523 行）。它同步探测 `new` 与 `url_changed` 候选。`select_targets`（约 108 行）把候选分为 `url_changed`、`new`、`kept`。任一 `url_changed` 候选 `probe_error` 会暂停整轮同步。
- `apply`（`src/subscription.rs:420`）按 `source_key` 配对。它覆盖阶段一至六：建组、就地更新、移出计划外频道、移动分组、新增频道、删除空组。阶段二无条件替换 `source_key`（约 541 行）。阶段三删除计划外且 `sync_follow` 的频道（约 528-567 行）。
- `stable_key` 依赖 `tvg-id`、名称与 URL 摘要（`src/subscription.rs:1919-1948`）。URL、名称或 `tvg-id` 同时变化时，`pair_channels` 可能找不到旧频道（约 1971-2023 行）。
- 同步提交要求整份配置 `revision` 相等（`src/subscription.rs:1058,1215`）。`mutate_admission` 每次保存配置都自增 revision（`src/state.rs:577-579`，`src/config/store.rs:118-135`）。
- 周期/手动引擎 `src/quality/engine.rs::run` 在函数入口拿 `admission_lock`，持有到探测与提交结束（约 369 行）。
- 手动校验按 `include_not_due=true` 运行（`src/quality/engine.rs:391-400`）。手动包含未到期频道。`run_now` 目前返回 `queued=0`。
- 手动频道（`channel.source_id` 为空）由 `engine` 写 `scope=manual` 结果并更新内存 `QualityState`（`src/quality/engine.rs:291-323,567-569`）。播放输出依赖它隐藏频道（`src/playlist.rs:135`）。
- 质量结果表 `quality_results` 有 `url_hash`、`checked_at`、`next_check_at`、`action`、`rule_hash`、`run_id`。gate 写的行 `run_id` 为空（`src/quality/gate.rs:435`）。非 admitted 行会被保留期清理（`src/quality/store.rs:149-163`）。upsert 只在 `excluded.checked_at >= checked_at` 时覆盖（`src/quality/store.rs:269-278`）。
- `SourceStatus` 由 `src/source_cache.rs::update_status` 写入 `cache/subs/status.json`（约 189-210 行）。它在 SQLite 事务之外。现有实现先克隆状态表、释放互斥锁、再落盘，存在并发丢更新窗口。
- `RunScope` 是 `All / Source(id) / Group(gid) / Channel(gid, cid)`（`src/quality/state.rs:101-107`）。`Group` 是已物化的配置分组 id。代码里的“源分组”是上游分组名，存在 `source.quality_groups`（`src/config/model.rs:1768-1770`），频道侧读 `extra["group_title"]`（`src/quality/exempt.rs:117-131`）。
- 手动校验请求字段为 `scope` 与 `id`：`all` 无额外字段；`source` 读 `id`；`group` 读 `id`；`channel` 读 `id="gid/cid"`（`src/http/routes/quality.rs:37-51`）。
- 前端质量页只挂了 `all` 与频道级入口（`frontend/src/quality-page.tsx:2080,3074`）。API 类型允许 `source` 与 `group`（`frontend/src/api.ts:307`）。`runQuality` 返回 `{ok, run_id, queued, measure_only}`（`frontend/src/api.ts:366-380`）。取消接口没有 `run_id` 参数（`src/http/routes/quality.rs:513`）。
- 同步抓取的正文不写入 `SourceCache`。只有聚合源请求会写（`src/http/routes/sub.rs:214-225`）。
- `ProbeSignature` 只含部分探测参数（`src/quality/admission.rs:60-86`）。它缺 `timeout_secs`、`speed_timeout_secs`、`max_playlist_kb`、`ffprobe_timeout_secs`、`max_ffprobe_per_run`。`memo_fingerprint` 覆盖实际档位与 `max_resolution_px`（`src/quality/gate.rs:672-691`）。
- Host 缓存键不含 `max_resolution_px`（`src/quality/gate.rs:695-711`）。Host 命中后只合并速率与延迟，不写 URL memo（约 854-896 行）。
- SQLite 使用单一共享连接。配置写入用 `write_lock`。`mutate` 先取 `write_lock`（`src/state.rs:513-517`）。`mutate_admission_full` 先取 `write_lock` 再拿连接（`src/state.rs:559-589`）。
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
| 单派发器 + 多 worker | 派发器管槽与队列。多个 worker 处理不同源。总探测数用全局信号量封顶。单源任务内可并发探测。 | **采用** |
| 单 worker | 一个 worker 依次处理源任务。 | 落选。一个慢源会阻塞其他源。 |
| 同源多任务并行 | 同一源的任务拆给多个 worker。 | 落选。URL 变化顺序、pending 状态、guard 统计与 apply 需要串行。 |

### 5.4 guard 范围

| 方案 | 做法 | 结论 |
| --- | --- | --- |
| 父任务全局聚合 | All 拆成按源子任务。父任务校验全部样本后计算 guard。成员变更在单一事务提交。 | **采用**。保持现有 All 全局 guard 语义。 |
| 按源 guard | 每个子任务各自计算阈值与比例。 | 落选。会改变 All 语义。小源更易触发安全阀。 |

### 5.5 缓存

| 方案 | 做法 | 结论 |
| --- | --- | --- |
| 正测量缓存 + single-flight | 缓存真实探测的测量。合并短时间内同 key 的重复探测。并发同 key 只发一次请求。 | **采用** |
| 负缓存 | 缓存失败测量，失败候选直接复用。 | v1 不做。负缓存跨源会驱动移出与拒绝。失败重试由 pending 退避处理。 |
| Host 缓存 | 同 host 共享速率与延迟。 | 保留。修正键并保持规则级、轮次级。不写入 URL 缓存与 single-flight。 |

### 5.6 配置联动原则

- 影响规划载荷的编辑：删除 pending，标记源重新同步。不得用旧 payload 重试。
- 只影响判定规则或探测参数的编辑：保留 pending，更新代次与指纹，重新探测。
- 只影响调度、worker、缓存、保留期的编辑：不改代次，不取消任务。直接调整运行时。
- 质量全局关闭、候选变免检：无探测 flush，清理 pending。

完整矩阵见 §12。

## 6. 数据模型

### 6.1 `quality_pending`

`quality_pending` 是事务性事实源。它保存每个延迟候选的身份、载荷、状态与重试信息。它与配置、结果、账本在同一事务写入。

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
  payload_version INTEGER NOT NULL DEFAULT 1,
  payload TEXT NOT NULL,              -- PlannedChannel 与目标 PlannedGroup 数据
  plan_hash TEXT NOT NULL,            -- 规划相关配置指纹
  state TEXT NOT NULL,                -- 'awaiting_probe' | 'awaiting_retry' | 'held'
  attempts INTEGER NOT NULL DEFAULT 0,
  guard_scope TEXT NOT NULL DEFAULT 'source', -- 'source' | 'all'
  next_due INTEGER NOT NULL DEFAULT 0,-- awaiting_probe: 租约到期；其他: 重试时间
  updated_at INTEGER NOT NULL
);

CREATE UNIQUE INDEX IF NOT EXISTS quality_pending_identity
  ON quality_pending(source_id, incarnation, kind,
                     existing_gid, existing_cid, planned_key);
CREATE INDEX IF NOT EXISTS quality_pending_due
  ON quality_pending(state, next_due);
CREATE INDEX IF NOT EXISTS quality_pending_source
  ON quality_pending(source_id, state);
```

规则：

- 现有频道身份用 `existing_gid`、`existing_cid`、`existing_key`、`existing_url_hash`。匹配配置里的旧频道时使用这些字段。不要只用计划键。
- 新候选没有现有身份。`existing_*` 为空。身份由 `planned_key` 确定。
- `payload` 保存 `PlannedChannel` 与目标 `PlannedGroup` 的必要字段。质量关闭或候选免检时，可以不抓取、不探测直接 flush。
- `payload_version` 标记载荷结构版本。版本不支持时删除该行并标记该源重新同步。
- `plan_hash` 是规划相关配置的指纹。提交时与当前配置比较。规划配置变化后旧行不得提交。
- `candidate_fingerprint` 与账本一致。规则或探测参数变化后指纹变化。见 §6.2。
- 同一源的 pending 行在同一事务整体替换：先删该源旧行，再插新行。同步总是覆盖旧状态。
- 不在内存维护 pending 镜像。查找以 SQLite 为准，使用上述索引。
- 状态：
  - `awaiting_probe`：已有任务持有。`next_due` 是租约到期时间。worker 在批次边界续租。任务崩溃后租约到期，扫描器回收。
  - `awaiting_retry`：失败或截断后等待重试。`next_due` 是重试时间。
  - `held`：被 guard 或安全阀暂停。`next_due` 是退避后的重试时间。`guard_scope` 记录原 guard 范围。
- `attempts`：失败、探测错误、held、removal_paused 时递增。通过、新同步代次、规则/探测参数编辑时归零。
- `guard_scope`：产生 held 的 guard 范围。`source` 表示单源任务；`all` 表示 All 父任务。重试沿用该范围。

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
  attempts INTEGER NOT NULL DEFAULT 0,
  checked_at INTEGER NOT NULL,        -- 真实探测时间
  next_check_at INTEGER NOT NULL,     -- 通过复用到期或失败重试时间
  measurement TEXT NOT NULL,          -- 持久测量，重启后可判定
  PRIMARY KEY (source_id, incarnation, candidate_fingerprint)
);
CREATE INDEX IF NOT EXISTS quality_ledger_prune ON quality_ledger(checked_at);
```

`candidate_fingerprint` 使用带长度前缀的规范编码，再做 SHA-256：

```text
SHA-256(
  "quality-ledger:v1" ||
  len(source_id)        || source_id ||
  len(incarnation)      || incarnation ||
  len(identity_key)     || identity_key ||
  len(canonical_url)    || canonical_url ||
  len(headers_digest)   || headers_digest ||
  len(proxy_digest)     || proxy_digest ||
  len(rule_hash)        || rule_hash ||
  len(probe_fingerprint)|| probe_fingerprint
)
```

规则：

- `identity_key` 对 `new` 用 `planned_key`。对 `url_change` 用 `existing_key`。这样 pending 在判定前身份稳定。
- `source_id` 与 `incarnation` 必须在指纹和主键里。不同源会重名。同 id 重建不复用旧账本。
- `rule_hash` 与 `probe_fingerprint` 必须包含影响判定的全部输入。见 §11.2。
- `measurement` 只存清洗后的错误摘要。不存完整 URL、userinfo 或鉴权头。见 §11.5。
- 账本行只在真实探测时写入。缓存命中、Host 复用、无探测 flush 不写账本。
- 测量行（`status=measured`）与最终 verdict 走不同事务：
  - 探测批次完成后，用短事务写测量行。它只拿连接锁，不拿 `admission_lock` 与 `write_lock`。它不改配置、结果与 pending。
  - 最终判定提交时，在同一事务写 verdict、配置、结果、pending 与源状态。
  - 不能先写最终 verdict 再 apply。测量行不是最终 verdict。
- `status = measured` 表示探测完成、判定尚未提交。重启后可用该测量直接判定，不重探。
- 复用规则：
  - 只有通过类 verdict（`admitted`、`kept`）可在有效期内复用。有效期按 `checked_at + 当前 interval_hours` 计算。
  - 失败、拒绝、移出、held、removal_paused、skipped 的 verdict 不得直接驱动移出或拒绝。它们只决定 `next_check_at` 与重试退避。到期后必须真实探测。
  - 手动 `bypass_cache` 绕过账本复用。见 §10、§13。
- 失败与暂停行的 `next_check_at` 是退避时间。不要写 0，也不要永久跳过。
- 源删除、转手工、停用、模式切出 sync、重建时清理该源账本。免检变化清理受影响源的行。更新或全量替换按 §12。
- 账本由维护循环按保留期裁剪。裁剪不得删除 pending 仍引用的行。见 §9。

### 6.3 `quality_source_state`

```sql
CREATE TABLE IF NOT EXISTS quality_source_state (
  source_id TEXT PRIMARY KEY,
  incarnation TEXT NOT NULL,
  generation INTEGER NOT NULL,
  plan_hash TEXT NOT NULL DEFAULT '',
  resync_due INTEGER NOT NULL DEFAULT 0,
  recovery_attempts INTEGER NOT NULL DEFAULT 0,
  recovery_next_due INTEGER NOT NULL DEFAULT 0,
  updated_at INTEGER NOT NULL
);
```

规则：

- `incarnation` 在源创建时生成。全量替换、导入、恢复或同 id 重建时换新值。旧任务与旧账本因此失效。
- `generation` 只由以下事件自增：
  - 同步 split 提交，且该源的 pending 集合或 `plan_hash` 发生变化。无变化的重复同步不自增。
  - 影响该源规划、判定、探测或质量开关的配置编辑。见 §12。
- worker 提交不自增 `generation`。worker 在任务代次下提交，并同步更新它修改的 pending 行。
- 配置钩子自增 `generation` 时，同时更新保留 pending 行的 `generation`。
- 重试任务取 `quality_source_state.generation` 作为任务代次。不读取 pending 行里的旧代次。
- `plan_hash` 是规划相关配置（源定义、`group_map`、`merge_*`、名称规则、过滤、`sync_follow` 等）的指纹。
- `resync_due` 标记需要立即重新同步的时刻。同步调度器把它视为到期。它与 `last_try` 独立。
- `recovery_*` 保存恢复性同步的尝试次数与下次时间。见 §9。
- 升级时为现有源补行：新 `incarnation`、`generation=1`、`plan_hash` 计算后写入。清理不匹配的 pending 与账本。

### 6.4 `quality_results` 扩展

`QualityResult` 增加字段：

| 字段 | 类型 | 说明 |
| --- | --- | --- |
| `measured_at` | i64 | 真实测量时间。非探测事件用事件时间。 |
| `cached` | bool | 判定是否复用通过测量。 |
| `source_generation` | u64 | 判定对应的源代次。手动频道用 0。 |
| `attempts` | u32 | 失败/暂停重试次数。通过时归零。 |
| `guard_scope` | text | 产生 held/removal_paused 的 guard 范围：`source` 或 `all`。 |

各 action 的字段取值：

| action | measured_at | cached | next_check_at |
| --- | --- | --- | --- |
| `admitted` / `kept` / `hidden` / `removed` / `rejected`（真实探测） | 探测时间 | 0 | 通过：`measured_at + 当前 interval_hours`；失败：`now + backoff(attempts)` |
| 通过但复用测量（`admitted` / `kept`） | 原测量时间 | 1 | `measured_at + 当前 interval_hours` |
| `held` / `removal_paused` | 探测时间 | 0 或 1 | `now + backoff(attempts)` |
| `skipped`（探测错误/复核跳过） | 判定时间或探测错误时间 | 0 | `now + backoff(attempts)` |
| `source_removed` | 移除事件时间 | 0 | 0 |
| 质量关闭 flush 的 `admitted` | 事件时间 | 0 | `事件时间 + 当前 interval_hours` |
| 手动只测量（`kept`） | 探测时间 | 0 或 1 | `measured_at + 当前 interval_hours` |

规则：

- `checked_at` 是本次判定提交时间。`measured_at` 是真实测量或事件时间。
- 通过结果的 `next_check_at` 从 `measured_at` 计算。缓存命中不推进 `next_check_at`。
- 失败与暂停结果的 `next_check_at` 使用退避。`attempts` 在结果行与 pending/账本中保持一致。
- upsert 排序：先比 `source_generation`（大者新）。相同代次比 `measured_at`（大者新）。再比 `checked_at`。再比动作优先级（结论类 > held/removal_paused/skipped > source_removed）。旧代次、旧测量、旧事件不能覆盖新结果。
- 手动频道结果用 `source_generation=0`、`scope=manual`。手动频道任务按槽串行。排序仍按上述规则。
- sync 的 `source_removed` 生成必须排除被 hold 或被 pending 保护的频道身份。见 §7.2。
- 迁移：新列先以可空加入。执行 `UPDATE quality_results SET measured_at = checked_at, cached = 0, source_generation = 0, attempts = 0, guard_scope = 'source' WHERE measured_at IS NULL`。旧行代次为 0。新源代次从 1 起。新提交代次更高，能覆盖旧行。

### 6.5 内存结构

```text
QualityQueue（派发器持有）
  slots: HashMap<SlotKey, Slot>          -- SlotKey::Source(id) | SlotKey::ManualChannel(gid,cid)
  manual_parents: VecDeque<ParentRun>     -- 排队的手动检测父运行
  active_parent: Option<run_id>           -- 最多一个活动检测父运行（可暂停）
  paused_parents: HashMap<run_id, ParentRun>
  runs: HashMap<run_id, ParentRun>        -- 活动、暂停与终态保留
  probe_runtime: ProbeRuntime

Slot
  running: Option<RunningTask { task_id, kind, generation, cancel_token, worker_id, lease_until }>
  queued: Vec<Task>                       -- 按任务键去重，按优先级排序

Task
  task_id, slot_key, kind,                -- admission_sync | admission_retry | detect
  source_id, incarnation, generation, scope,
  run_id, parent_run_id, guard_scope,
  body: Option<String>, body_lazy: bool,  -- 正文超预算时为 None/lazy
  bypass_cache: bool, include_not_due: bool,
  cursor

ParentRun
  run_id, trigger, scope, state,          -- queued / active / paused / done / cancelled / failed
  cancel_token, budgets, samples,
  children: HashMap<SlotKey, ChildState>

ProbeRuntime（AppState 进程级）
  probe_semaphore, capture_semaphore, ffprobe_semaphore,
  ffprobe_counter（按父任务或独立任务分组）, epoch

ProbeCache（AppState 进程级）
  entries: LRU<TTL>                       -- key -> CachedMeasurement
  inflight: HashMap<key, InFlightProbe>   -- 含 epoch
  stats
```

规则：

- 不保留 pending 内存镜像。状态从 SQLite 读。
- 任务正文内存预算：所有排队任务正文合计不超过 16 MiB。超出时丢弃最旧排队正文，设 `body_lazy=true`。worker 执行时用 pending payload 构造工作项。正文不写日志、状态或数据库。
- 运行中的正文由 worker 持有。worker 数有上限。
- `ProbeRuntime` 的并发与样本内存上限由全局共享。worker 数增加不放大总探测数。配置变化时重建容量，在途许可完成后自然释放。
- `ProbeCache` 与在途条目带 `epoch`。关闭缓存、关闭质量或清空时递增 `epoch`。旧代次结果不得写回缓存或通知等待者。

### 6.6 `SourceStatus` 只做展示

- `quality_pending` 与账本是事务性事实源。`SourceStatus` 不承载 pending 标记或重试状态。
- `gate_phase` 取值增加 `queued`。同步提交后写 `queued`。worker 写 `gating`、`paused`、`cancelled`、`done`。
- 同步不得用 `done` 覆盖仍在排队或探测的门控进度。
- 最后一个 pending 清理或任务结束时，由清理者写终态 `done` 或清除 `queued`。见 §8.3、§12。
- 进度写入节流：状态变化立即写；进度最多每 5 秒写一次。落盘由单一写者串行执行，修复 `update_status` 的读改写竞态。避免多个 worker 频繁重写整张 `status.json`。
- 启动时把残留 `gating` 归一到实际队列状态。没有任务与 pending 的源写 `done` 或清空。

## 7. 同步流程与 apply 保持

### 7.1 同步流程

```text
fetch
  └─ 失败：写错误与 last_try，结束
parse → plan
  └─ max_channels、空清单拦截照旧
split
  ├─ 替换映射：见下
  ├─ 延迟候选：质量开启且未免检、且属于 new 或 url_change 且 sync_follow=true
  └─ 立即候选：其余频道
apply(hold = 延迟现有身份 + 延迟计划键)
  └─ 事务 sync_commit（见下）
enqueue AdmissionTask(kind=admission_sync, source_id, incarnation, generation, body?)
  └─ status.gate_phase = "queued"
```

替换映射：

- 现有 `pair_channels` 找到的现有频道按正常配对。
- 计划外、`sync_follow=true` 的旧频道可能与延迟新候选是同一频道。匹配依据：`rule_key`、名称、`tvg-id`、稳定基键、源内位置。
- 匹配成功时，把该候选改写为 `url_change`。pending 记录旧频道身份。立即 apply 保持旧频道，不新增新候选。
- 匹配有歧义时，保守保留旧频道，等候选判定。不要把旧频道立即移出。
- 只有与延迟候选无关的计划外频道才立即移出。
- 增加 URL+改名、URL+`tvg-id`、无 `tvg-id` 且空名称的用例。

同步事务 `sync_commit`：

- 调用方已持有 `admission_lock`。内部入口不再取锁。外部配置写入走 §12 的钩子。
- 事务内读取最新配置。源定义或规划相关配置变化时，重新规划一次。仍不一致则本轮返回冲突。不要使用全局 revision 相等作为判据。
- 写入：配置（立即部分，带 hold）、结果（`source_removed` 等）、整体替换该源 pending、源状态。源状态仅在 pending 集合或 `plan_hash` 变化时自增 `generation`。
- 新 pending 行：`state=awaiting_probe`、`next_due=now + 180 秒`（租约）、`attempts=0`、`generation=当前代次`、`plan_hash`、`payload_version`。
- 同步提交不写账本。
- 事务提交后把任务放入该源槽。任务键为 `(slot, admission_sync)`。新同步替换旧 `admission_sync`。不替换 `admission_retry`。
- 任务正文超内存预算时不入内存：任务 `body=None`、`body_lazy=true`。worker 用 pending payload 构造工作项。不重新抓取。这样与同步提交的计划保持一致。

### 7.2 apply 保持语义

`apply` 新增 `hold: &HoldSet`。`HoldSet` 按现有频道身份匹配：`existing_gid`、`existing_cid`、`existing_key`。同时携带延迟候选的计划键。不得只按计划键匹配。

| 阶段 | 正常行为 | 对 hold 的行为 |
| --- | --- | --- |
| 一：目标分组 | 解析或创建分组 | 只为立即候选与已存在的 hold 旧频道建组。只含 hold 候选的新目标组不创建 |
| 二：就地更新 | 更新字段、替换 `source_key` | 配对后把 `planned.key` 记入已消费集合。不更新字段。不替换旧 `source_key`。不改名称、URL、请求头、上游字段 |
| 三：移出 | 删除计划外且 `sync_follow` 的频道 | 按 hold 现有身份先检查。hold 频道不加入 `remove_keys` |
| 四：移动分组 | 按计划移动 | 跳过 |
| 五：新增 | 添加计划中的新频道 | 跳过 hold 的 `planned.key` 与延迟新候选键。用已消费集合阻止重复新增 |
| 六：空组清理 | 删除空同步组 | 有 hold 频道、pending 行或已保留目标的组不删除 |

规则：

- 阶段二必须把 hold 频道的 `planned.key` 加入已消费集合。否则阶段五会把同一 `source_key` 当成新候选新增，产生重复键与未探测新 URL。
- 阶段五跳过集合 = 所有延迟新候选 `planned_key` + 所有 hold `url_change` 的 `planned_key`。
- `url_change` 通过后的定向 apply 负责：更新 URL 与上游字段、按目标移动或新建分组、分组改名与同步标记、旧键到新键迁移、空组清理、`gid/cid` 回填。全部与结果、账本、pending 清理同事务。
- 新候选被拒绝后，如果目标组只因该候选保留，执行一次空组清理。复用阶段六 helper。
- 全量 `apply` 与定向 apply 共用 helper。至少覆盖：分组解析/创建/清理、频道构建、字段写入、键迁移、移动。
- `source_removed` 合成排除 hold 频道与仍被 pending 保护的频道。
- 回归测试覆盖阶段一空组、阶段二+五组合、阶段三 hold、阶段四、阶段六、URL 变化换组、键迁移、被拒新候选空组回收、`source_removed` 不误报。

## 8. 任务调度与执行

### 8.1 槽、派发器、任务键与优先级

- 派发器持有槽与队列。派发器不探测。
- 槽键（`SlotKey`）：
  - `Source(source_id)`：同步源及其待决候选。
  - `ManualChannel(gid, cid)`：手动频道。手动频道没有 `source_id`、pending 或账本。
- 每个槽为 `running + queued`。派发器只派发没有 `running` 的槽。worker 不在槽锁上阻塞等待。
- 任务键与替换：
  - `admission_sync`：键 `(slot, admission_sync)`。同源新同步替换旧同步准入任务。
  - `admission_retry`：键 `(slot, admission_retry)`。新重试替换旧重试。**不得替换 `admission_sync`。`admission_sync` 也不替换它，而是两者共存；同步任务优先。**
  - `detect`：键 `(slot, detect, scope_kind, scope_value, run_id)`。子任务只在父运行激活时创建。同键替换。
- 检测父运行串行：
  - 同一时刻最多一个检测父运行处于 `active` 或 `paused`。`Active` 的父运行可被手动请求暂停。暂停在子任务边界生效：不再派发新子任务；运行中的子任务完成当前批次后让出。手动父运行随后运行。结束后恢复原父运行剩余子任务。
  - 手动父运行优先于排队中的周期父运行。同范围、同类型的排队手动请求替换旧请求。
  - 取消只作用于该父运行的子任务。准入任务不受影响。
  - 父运行的全部子任务进入终态（完成、丢弃、取消）后，父运行才结束。
- 优先级：手动（手动父运行子任务、手动频道） > `admission_sync` > 周期/恢复 `detect` > `admission_retry`。同优先级按槽轮转。排队超过 300 秒的任务提升一级（不越过手动）。防止重试与重源饿死其他任务。
- `admission_sync`/`admission_retry` 运行中可在批次边界让出：若同槽有更高优先级任务排队，保存剩余 pending 状态为 `awaiting_retry`（`next_due=now`），入队 `admission_retry`，释放槽。手动任务优先。检测子任务通过父运行暂停让出。
- 派发记录 `task_id` 与 `generation`。worker 回写结果与剩余分片时做 CAS。槽已替换就不写回。
- 替换严格按 `generation`、源实例与 `plan_hash` 判断。旧任务已落的测量行可保留。配置、结果、verdict 与 pending 结论不得提交。

### 8.2 worker 池、并发与时间片

- `quality.worker_count` 默认 2，范围 1–32。有效 worker 数 = `min(worker_count, max(1, concurrency))`。
- `quality.concurrency` 是**所有 worker 合计**的同时探测数。语义从“单轮并发”改为“全局并发”。规则页提示同步修改。
- 单源任务内并发：worker 对当前源任务可同时发起最多 `concurrency` 个探测。采用批量 futures + 全局信号量。单源独占系统时可达到 `concurrency` 并发，不低于现有引擎。
- 进程级共享探测门（`ProbeRuntime`）：
  - 全局探测信号量：容量 `quality.concurrency`。
  - 采样内存信号量：沿用 `capture_permits` 与 8 MiB 上限。
  - ffprobe 信号量：容量 `quality.probe_concurrency`。
  - 预算与计数按任务组共享：
    - 检测父运行与独立准入任务各为一个任务组。
    - 父任务持有流量预算、时限、频道上限、ffprobe 计数。子任务共享。
- 任务时间片与让出：
  - 每完成一批探测（批次大小建议 `concurrency` 或 `max(1, max_channels_per_run)` 中较小者）检查取消、让出请求、软预算与超时。
  - 软预算：`gate_time_budget_secs`。0 表示不限制。达到后结束本轮探测，进入判定/截断。
  - 硬超时：600 秒（若软预算更大，用软预算）。超时取消任务，剩余 pending 置 `awaiting_retry`、`next_due=now`，入队重试。
  - 租约：`awaiting_probe` 的 `next_due` 为 180 秒后。worker 每批续租。崩溃后扫描器在租约到期时回收。
- worker 监督：
  - 用 JoinSet 捕获 worker panic。worker 退出后重建，直到恢复有效数量。
  - 任务 panic 或 JoinError 时，清理槽的 `running`，保留 pending 并安排重试。
  - 配置变更 `worker_count` 时扩缩 worker 池：扩容立即生效；缩容等当前任务结束。
  - `concurrency` 变更时重建全局信号量容量。在途探测完成自然释放。
- 状态进度写入节流。见 §6.6。

### 8.3 worker 任务生命周期

```text
QUEUED
  │ 派发
  ▼
PROBING         只写账本测量（独立短事务）
  │ 取消/替换 → SUPERSEDED：丢配置/结果/verdict，保留账本测量，pending 不变
  │ 让出/截断/超时 → 剩余 pending 置 awaiting_retry，入队 admission_retry
  │ 预算/时限/上限 → 进入判定（按已测子集）
  ▼
DECIDING        样本校验 + guard（整源或父任务）
  ▼
COMMITTING      单事务：复核 → 定向 apply → 结果/账本 verdict/pending
  │
  ├─ 完成 → DONE：清 pending，写源终态
  ├─ guard/probe_error → PAUSED：pending held/awaiting_retry，写退避
  └─ 源删除/停用/质量关闭/flush → DROPPED/FLUSHED
```

规则：

- 测量行用独立短事务，只拿连接锁。它不拿 `admission_lock`/`write_lock`。每批合并为一个事务。批次大小与批次时间受限。
- 判定后的 verdict、配置、结果、pending、源状态用单事务提交。
- 任务取消/替换时，已写测量行可保留。它们按指纹复用。判定不得提交。
- 任务结束时，若该源已无 pending 且无排队任务，清理者写 `gate_phase="done"` 或清除 `queued`。若还有 pending，保持 `queued`/`gating`，由后续任务续跑。
- 质量关闭或免检的 flush 任务无探测。写结果（`admitted`，`measured_at=事件时间`，`cached=0`）、执行定向 apply、清 pending。不写账本。

### 8.4 guard 聚合

- guard 在每个任务或父任务范围聚合。不得在分片上提交成员变更。
- 独立准入任务：该源任务范围聚合。
- 周期/手动 All：父任务聚合所有子任务样本。父任务先校验，再算 guard。所有源成员变更在**单一事务**提交。
- 周期/手动 Source、配置 Group、源分组、源频道：按该范围父任务聚合。
- 统计口径：
  - `tested`：范围内唯一真实探测样本数。同 URL 同身份只计一次。
  - `removals`：将被移出的候选数。包括 `url_change` 失败与物化频道失败（在允许移出的范围内）。
  - 不计入 `tested`/`removals`：`probe_error` 样本、ProbeCache 复用样本、Host 缓存或 Host 合并复用样本。
  - 缓存或 Host 复用不得单独触发移除。复用导致失败判定时，必须真实探测。见 §11.3。
  - `base_channels`：已物化且参加检测的频道数。Source 任务按该源；All 父任务按全局。
- 父任务提交顺序：
  1. 所有子任务只探测并写测量行，回报紧凑样本摘要。
  2. 父任务暂停/完成边界。此时校验所有子任务：源仍存在、启用、`mode=sync`、`incarnation` 与 `generation` 一致、质量开启、候选未免检、规则与探测指纹未变。
  3. 失效子任务的样本剔除。其 pending 按 §8.6 处理。
  4. 用有效样本算 guard。
  5. 未触发：在单一事务内复核全部候选并应用所有源变更。复核在事务内进行。任一候选失效就从本次样本剔除并重新计算 guard。若重算后触发 guard，则不改任何成员。
  6. 触发：不提交任何成员变更。结果写 `held`/`removal_paused`。pending 置 `held`，记录 `guard_scope`、递增 `attempts`、写退避 `next_due`。
- 单源任务：校验、guard、提交在同一事务完成。
- 截断或超时：
  - 按已测子集计算 guard。
  - 未测候选保留 `awaiting_retry`，`next_due=now`，由重试任务继续。
  - 不得把未测候选当成失败或移出。
- `probe_error`：
  - `url_change` 候选 `probe_error`：暂停该源任务的成员变更。旧 URL 保留。pending 置 `awaiting_retry`，写退避。结果写 `skipped`/`held`。其他候选的通过结果也不提交。
  - 新候选 `probe_error`：该候选 `awaiting_retry`、`skipped`。其他候选可正常判定与提交。
  - 物化频道 `probe_error`：该频道写 `skipped`、`next_check_at=退避`。不影响其他频道。
- `held` 重试的 guard 范围：
  - pending 行记录 `guard_scope`。
  - `source` 范围的 held 行由单源重试任务聚合。
  - `all` 范围的 held 行由扫描器聚合成一个合成 All 父任务，按全局 guard 重试。
  - 物化频道的 `removal_paused` 结果记录 `guard_scope`。重试按同样范围聚合。结果行带 `attempts` 与 `next_check_at`。到期由检测任务重试。

### 8.5 pending 状态机与重试

状态：`awaiting_probe`（任务持有，租约）、`awaiting_retry`（退避到期后重试）、`held`（guard 暂停）。

转移：

| 候选 | 探测结果 | 无 guard 触发 | guard 触发 |
| --- | --- | --- | --- |
| 新候选 | 通过 | 新增频道，写 `admitted`，清 pending | 不新增，写 `held`，pending `held`，记录 `guard_scope` |
| 新候选 | 判定失败 | 不新增，写 `rejected`，pending `awaiting_retry`，attempts+1 | 写 `held`/`removal_paused`，pending `held`，attempts+1（不拒绝） |
| 新候选 | `probe_error` | 写 `skipped`，pending `awaiting_retry`，attempts+1 | 同左（不新增） |
| `url_change` | 通过 | 更新 URL/字段/分组/键，写 `admitted`，清 pending | 保留旧 URL，写 `held`，pending `held`，attempts+1 |
| `url_change` | 判定失败 | 移出频道，写 `removed`，清 pending | 保留旧 URL，写 `removal_paused`，pending `held`，attempts+1 |
| `url_change` | `probe_error` | 保留旧 URL，写 `skipped`，pending `awaiting_retry`，attempts+1；暂停该源成员变更 | 同左 |

规则：

- 退避沿用 `subscription::backoff_secs`：60 秒起，按 2 倍递增，上限 1 小时。参数是 `attempts`。
- `attempts` 在失败、`probe_error`、held、removal_paused 时递增。通过、新同步代次、规则/探测参数编辑、代次变化时归零。
- `next_due` 写入 pending。账本 `next_check_at` 同步写入。结果行 `next_check_at` 与 `attempts` 同步写入。
- 同步替换 pending 行时，新代次行从 `attempts=0` 开始。规则/探测编辑路径保留旧行但规则指纹变化，视为新判定：`attempts` 归零，`next_due=now`，重新探测。
- 重试任务先查账本：
  - `admitted`/`kept` 且 `checked_at + 当前 interval > now` → 不探测，复用通过测量。仍受手动 `bypass_cache` 约束。
  - 其他状态或已到期 → 真实探测。失败 verdict 不直接复用为移出或拒绝。
- 手动 `bypass_cache=true`：绕过 ProbeCache、账本复用与 single-flight 等待。执行真实探测并更新账本与缓存。
- 手动检测包含范围内全部频道与 pending 候选，不论是否到期（`include_not_due`）。周期检测只取到期。
- URL 变化失败按当前语义移出频道。`probe_error` 与 guard 暂停不移出。若产品以后要改为“保留旧 URL”，只改这一行转移与结果动作。
- 质量关闭或候选变为免检：无探测 flush。新候选直接新增；URL 变化直接更新。清理 pending。不写账本。
- 源删除、停用、模式切出 sync、`sync_follow=false`、频道删除：清理 pending，取消任务。
- 所有 verdict 的转移与配置、结果、账本、pending 在同一事务完成。测量行按 §6.2 独立短事务。

### 8.6 提交复核

worker 提交在 `admission_lock` 内的 SQLite 事务中读取最新配置。逐候选复核：

- 源存在、`enabled=true`、`mode=="sync"`。
- `incarnation` 与任务一致。`generation` 与源状态一致。
- `plan_hash` 与 pending 行一致。
- 质量开启。手动只测量任务除外。
- 候选未命中免检。
- `sync_follow=true`。
- 当前有效规则与探测指纹与探测时一致。
- `url_change`：现有频道仍存在，`gid/cid` 一致，`source_key` 等于旧键，当前 URL hash 等于旧 URL hash。
- 新候选：同 `source_id` 下不存在同 `source_key` 的频道。其他源的同名键不算存在。
- 目标分组与名称按当前配置重新解析后与 pending 记录一致（由 `plan_hash` 与 payload 校验）。

复核失败的处理是确定的：

| 失败条件 | pending 处理 | 结果/账本 |
| --- | --- | --- |
| 源删除、停用、模式切出 sync、质量关闭、候选免检、`sync_follow=false`、频道删除或移动 | 清理 pending。质量关闭/免检走无探测 flush | 不写 verdict。已写测量行可保留 |
| 管理员改了频道 URL、换键 | 清理该 pending。该源标记重新同步 | 不写 verdict |
| `generation`/`plan_hash`/`incarnation` 不一致 | 丢弃本轮判定。由新任务或重新同步处理 | 不写 verdict |
| 规则或探测指纹变化，源与身份仍有效 | 保留 pending，置 `awaiting_retry`、`next_due=now`、`attempts=0`，更新记录指纹 | 不写 verdict。旧测量行指纹不同，不会复用 |
| 源或频道仍有效但其他复核异常 | 置 `awaiting_retry`，退避 | 不写 verdict |

- “不写账本”指不写 verdict 与结果。已提交的 `status=measured` 测量行可保留。若指纹仍匹配，后续任务可复用测量进入判定。
- 提交事务包含：定向 apply、`gid/cid` 回填、结果 upsert、账本 verdict、pending 状态更新/清理、键迁移相关结果行迁移。
- 键迁移：`url_change` 通过时，旧键到新键的迁移、结果行迁移与 pending 清理在同一事务完成。

### 8.7 范围

范围类型互斥并带来源限定：

| 范围 | 表达 | 说明 |
| --- | --- | --- |
| 订阅源 | `Source { source_id }` | 包含该源已物化频道与 pending 候选 |
| 订阅源分组 | `UpstreamGroup { source_id, name }` | 上游分组名。不是配置分组 |
| 订阅源频道 | `SourceKey { source_id, key }` | 用稳定键定位。pending 新频道也可定位 |
| 配置分组 | `Group { gid }` | 保留现有语义 |
| 配置频道 | `Channel { gid, cid }` | 保留现有语义 |
| 全部 | `All` | 拆成按源子任务与手动频道任务 |

规则：

- 源分组匹配：已物化频道读 `extra["group_title"]`。pending 候选取 `payload.source_group`。不要依赖 `Group.source_group`。
- 源频道匹配：先查当前 `source_key`。再查 pending 的 `existing_key` 与 `planned_key` 及迁移映射。一个频道同时命中多个键时只取一个。
- 配置分组 `Group(gid)` 范围包含：组内物化频道；目标解析到该组的 pending 候选（`PlannedGroup.merge_id` 或目标匹配）。无法解析就不包含 pending。
- 跨源范围拆成按源子任务与手动频道子任务。父任务汇总统计、取消与 guard。
- 同源范围任务与全源任务按 §8.1 键规则共存。范围任务不顶掉准入任务。
- 范围存在与活跃校验必须考虑 pending：
  - `scope_exists`：源存在；源分组在已物化频道或 pending 中存在；源频道在物化频道或 pending 中存在。
  - `scope_has_active`：范围内有未免检的物化频道或 pending 候选。只有 pending 新候选的范围也是有效范围。
- 工作项过滤（沿用现有 `due_targets` 语义并补齐）：
  - 跳过归档分组、空 URL 频道、`passthrough` 且 `probe_passthrough=false` 的频道。
  - 跳过停用源、免检频道。
  - 跳过规则关闭的频道（`measure_only` 除外）。
  - 跳过有同身份 pending `url_change` 的物化旧 URL 频道。它只处理 pending 新 URL。
  - `rule_hash` 或探测指纹变化视为到期。
  - 手动触发包含未到期对象。周期触发只取 `next_check_at <= now` 或过期对象。
- 现有 API 的 `group` 仍是配置分组。新增范围用新字段，保持旧请求兼容。

### 8.8 工作项来源

每个任务先构造工作项（`WorkItem`）。工作项有三类：物化频道、pending 候选、手动频道。

| 任务 | 工作项 |
| --- | --- |
| `admission_sync` | 该源全部 pending 行。有正文时重新规划；无正文（lazy）时用 pending payload |
| `admission_retry` | 该源到期 pending 行。用 pending payload，不抓取 |
| 周期检测（detect） | 范围内到期物化频道 + 范围内到期 pending 行 |
| 手动检测（detect） | 范围内全部物化频道 + 范围内全部 pending 行（含未到期）。默认 `bypass_cache=true` |
| All 子任务 | 该源或手动频道的对应工作项 |
| 手动频道子任务 | 该手动频道；不读 pending、不写账本；写 `scope=manual` 结果并更新 `QualityState` |

规则：

- 物化频道若有同身份 pending `url_change` 行，跳过旧 URL 频道。只处理 pending 新 URL。
- 物化频道若有其他 pending 行仍在等待，按 pending 行处理。
- 所有真实探测都写账本。准入与检测共用 §8.5 的转移表。
- 检测任务对物化频道也写账本（含 verdict），供重启跳过与指纹校验。
- 手动频道的失败处理沿用现有规则：`offline_on_fail=true` 且超过 `stale_keep_secs` 时 `hidden`；否则 `kept`。探测错误不隐藏。提交后更新内存 `QualityState`。重启从结果表水合手工隐藏状态。
- `measure_only`（质量关闭）：同步频道只测量，不写结果、不改配置；手动频道写 `kept` 结果并更新 `QualityState`，与现有行为一致。`measure_only` 任务跳过提交复核里的“质量开启”检查，不写 pending/账本 verdict。
- 迁移期保留旧 engine 时，它必须跳过所有 pending 身份：pending `url_change` 的旧 URL 频道与 pending 新候选。pending 候选只由队列处理。目标形态是全部检测入队。

### 8.9 待决到期扫描

- 质量调度循环每 30 秒扫描 `quality_pending`。选择 `next_due <= now` 且 `state` 任意（`awaiting_probe` 仅在租约到期时命中）的行。
- 跳过对应槽已有 `running` 或 `queued` 任务的源。避免与同步准入、检测子任务、重试任务重复调度。
- 按 `guard_scope` 分组：
  - `source`：按源分组，为每个源入队 `admission_retry` 任务。工作项来自 pending payload，不抓取。
  - `all`：把到期 held 源聚合成一个合成 All 父运行。按全局 guard 重试。子任务按槽执行。
- `admission_retry` 键与 `admission_sync` 分开。重试不替换同步准入任务。同步任务优先。
- 扫描器不拿 `sync_lock`。它不抓取正文。
- 到期扫描间隔 30 秒。任务并发与优先级由派发器管理。
- 同步正在运行同一源时，扫描器看到该源槽忙，跳过。同步提交后替换 pending 行并自增 generation。旧任务在提交复核时被丢弃。新同步任务接管新状态。
- 配置变更让任务失效时，钩子按 §12 处理：规划编辑删除 pending 并标记重新同步；规则/探测编辑保留 pending、更新代次、置 `next_due=now`；扫描器在槽空闲时重试。
- 任务截断/超时/让出后，worker 把剩余行置 `awaiting_retry`、`next_due=now`，并直接入队 `admission_retry`。回写前做 CAS。槽被新同步替换时放弃回写。
- 源删除、停用、模式切出 sync、质量关闭时，钩子清理 pending。扫描器不会重建任务。
- 启动恢复单独处理租约已过期的 `awaiting_probe` 行与待重抓源。见 §9。

## 9. 重启恢复

### 9.1 启动顺序

1. 打开数据库，初始化或升级表结构。执行迁移与回填（见 §14）。
2. 加载配置、结果、pending、账本、源状态。
3. 为缺少 `quality_source_state` 的源补行：新 `incarnation`、`generation=1`、`plan_hash`。删除源不存在、实例不匹配、`payload_version` 不支持的 pending 与账本行。不支持的 pending 行额外标记源重新同步。
4. 启动派发器与 worker。
5. 启动恢复流程。再启动正常同步与质量调度。
6. 启动时把残留 `gating` 归一。租约未到期的 `awaiting_probe` 由对应任务续跑；租约到期的由扫描器回收。

### 9.2 恢复流程

```text
读 quality_pending 的源集合
  ├─ 源不存在 / 停用 / mode != sync
  │    └─ 清理该源 pending 与账本
  ├─ 质量关闭 / 全部免检
  │    └─ 用 pending payload 无探测 flush，清理 pending
  └─ 其他源：立即重新同步
       ├─ 使用 source_state.resync_due / 恢复标记，不受 last_try / 正常间隔 / 退避限制
       ├─ fetch → plan → split → sync_commit（替换 pending、按需 bump generation）
       ├─ 入队 admission_sync
       └─ fetch 失败：保留 pending，写 recovery_attempts / recovery_next_due 退避，不丢标记
```

- 恢复重试使用 `quality_source_state.recovery_attempts` 与 `recovery_next_due`。退避沿用 `backoff_secs`。
- 恢复请求清理 pending 或源状态时，清空恢复标记。
- 恢复流程完成后，正常同步按 `last_try` / `next_run_at` 运行。恢复不被持久化的 `last_try` 推迟。
- 没有 pending 的源不抓取、不探测。周期任务按 `next_check_at` 决定是否检查。

worker 跳过规则：

- `admitted`/`kept` 账本指纹匹配，且 `checked_at + 当前 interval_hours > now` → 不探测，复用通过测量进入判定。受手动 `bypass_cache` 约束。
- `status=measured` 且 `checked_at + 当前 interval_hours > now` → 不探测，使用测量判定并提交。
- 其他状态或已到期，或无记录 → 真实探测。
- 失败、拒绝、移出、held、removal_paused、skipped 账本不直接驱动移出或拒绝。它们只决定重试时间。
- 查询账本必须同时校验当前配置指纹：规则、探测参数、URL、请求头、代理。指纹不匹配时不复用。
- 不恢复内存测量缓存。缓存是重复探测优化，不是检测事实源。

### 9.3 崩溃窗口

| 崩溃点 | 恢复结果 |
| --- | --- |
| 立即提交后、入队前 | pending 与配置同事务已提交。租约到期后扫描器或恢复流程重抓并重建任务 |
| 探测批次后、判定前 | 账本有 `measured` 行且有效期未到。恢复不重探，直接判定 |
| 判定提交前 | 配置、结果、pending 未变。账本测量可复用（通过类）或重新探测（失败类）。pending 保留 |
| 判定提交后 | 全部已提交。pending 已清理或进入重试 |

### 9.4 账本治理

- 每日维护循环裁剪账本。保留期使用 `quality.result_retention_days`（0 = 不自动清理）。分批删除，每批限制行数，避免长时间占用连接。
- 按 `(source_id, incarnation, candidate_fingerprint)` 增长。可按源保留当前 `(source_key)` 的最新指纹或按保留期裁剪。
- pending 仍引用的账本行不得删除。
- 源删除、转手工、停用、模式切出 sync、免检变化或源重建时清理对应账本。见 §12。
- 维护循环同时清理孤立 pending（源不存在）与过期租约。使用索引 `(state, next_due)`、`(source_id, state)`。

### 9.5 规则版本变化

- `ProbeSignature` 或规则哈希新增字段会改变所有候选指纹。升级后旧结果与旧账本不再匹配。首次检测会全量重探。
- 这是预期的一次性成本。升级说明需标注。可安排在低峰期。旧结果行按迁移保留展示，不回写代次。

## 10. 配置与默认值

新字段放全局 `[quality]`。不要放 `QualityRules`、`QualityOverride` 或 `EffectiveRules`。这些字段是运行参数，不是频道判定规则。

| 字段 | 默认 | 范围 | 说明 |
| --- | --- | --- | --- |
| `quality.worker_count` | 2 | 1–32 | 同时处理的槽任务数。有效值不超过 `concurrency` |
| `quality.concurrency` | 2 | 1–32 | **所有 worker 合计**的同时探测数。语义变更 |
| `quality.probe_cache_enabled` | false | — | 测量缓存开关。缓存阶段验收通过后默认改为 true |
| `quality.probe_cache_ttl_secs` | 120 | 0–600 | 正缓存窗口。0 = 关闭 |
| `quality.probe_cache_max_entries` | 2048 | 16–16384 | LRU 条目上限。按 128 MB 目标收紧 |
| `quality.queue_enabled` | true | — | 过渡期回滚开关。见 §14。稳定后删除 |

说明：

- 删除未开放的 `probe_cache_negative_ttl_secs`。v1 不做负缓存。不要保留死字段。
- TTL 上限 600 秒，小于最小检测周期 1 小时。不再写 `ttl < interval_hours*3600` 这类恒成立约束。
- `probe_cache_enabled` 默认 false 是发布门禁：队列版本先不发缓存。缓存阶段完成 §11 的全部修复与测试后改默认 true。若同版本发布完整缓存，可直接默认 true。
- 服务端 `validate_quality` 校验所有字段。读取与保存都校验。前端 `min/max` 只是提示。
- 运行时生效：
  - `worker_count`：派发器扩缩 worker 池。扩容立即生效，缩容等当前任务结束。
  - `concurrency`：重建全局探测信号量。在途探测完成自然释放。
  - `probe_cache_*`：从当前配置快照读取。`enabled=false` 或 `ttl=0` 清空缓存并递增 `epoch`，同时失效在途结果。`max_entries` 调小立即裁剪。
  - `queue_enabled`：切换见 §14。
- 规则页放「运行参数」卡片。位置紧跟“校验并发”。
  - 工作线程：提示“同时处理的槽任务数。总探测数仍由校验并发封顶。”
  - 校验并发：提示改为“所有 worker 合计的同时探测数”。
  - 检测缓存：开关、成功缓存（秒）、最大条目。提示“只合并短时间内重复的探测，不替代定期检测。缓存只在内存。失败判定不复用缓存。”
- 场景预设不改 `worker_count`、缓存配置与 `queue_enabled`。预设“并发”文案标注“全局并发”。
- 手动检测请求增加 `bypass_cache`。默认 true。绕过 ProbeCache、账本复用与 single-flight 等待。
- 状态接口增加缓存统计：条目数、命中、未命中、过期、驱逐、single-flight 合并、手动绕过。
- 结果接口增加 `measured_at`、`cached`、`attempts`。运行摘要分开统计真实探测数、缓存复用数、排队等待时间。
- 质量关闭时，手动请求仍可按 `measure_only` 执行：只测量，不改配置与 pending。定时、准入任务不探测。见 §8.8、§12。

## 11. 缓存设计

### 11.1 分层

| 层 | 生命周期 | 职责 |
| --- | --- | --- |
| 运行内去重 | 单任务/单父任务 | 同任务内相同 key 只探测一次 |
| `ProbeCache` | 进程 | 跨任务、跨 worker 的通过测量复用。LRU + TTL |
| single-flight | 进程 | 并发同 key 只发一次真实探测。等待者共享真实测量 |
| Host 缓存 | 规则级、轮次级 | 同 host 速率/延迟共享。独立于 URL 缓存 |

- 用进程级 `ProbeCache` 替换现有单轮 `RunMemo`。现有 `RunMemo` 无 TTL、无 single-flight、无统计、无跨 worker 共享。
- 保留一个薄的运行上下文：配置快照、实际探测签名、手动 bypass、运行内去重。
- 不持久化 `ProbeCache`。重启恢复由账本与 pending 负责。
- Host 合并发生在直接探测结果之上。它不进入 `ProbeCache`，也不进入 single-flight 结果共享。见 §11.6。

### 11.2 key

缓存 key 使用带长度前缀的规范序列化，再做 SHA-256。至少 128 位。不要用 `DefaultHasher`。

key 输入：

- 实际探测 URL：若解析脚本生效，用解析后的实际 URL。同时加入解析脚本、参数与配置 URL 的指纹。不要只按配置 URL 建 key，也不要只按解析后 URL 而不含解析器指纹。
- 实际生效档位与能力：规则自动提升、DASH 降级后的最终档位。包含 `ffprobe` 是否实际执行。ffprobe 因 `max_ffprobe_per_run` 或预算被跳过时，标记 `ffprobe_skipped`。
- 有效 `max_resolution_px`。
- 全部影响测量的探测参数：`timeout_secs`、`speed_timeout_secs`、`max_playlist_kb`、采样字节、采样时长、采样段数、ffprobe 开关、ffprobe 就绪状态、ffprobe 采样、门槛、超时、每轮上限。
- 实际发送的 headers：校验后规范化名称与顺序。不改变值。
- 有效代理身份：与实际客户端构造同源。无效代理回退直连时按直连身份处理。
- 域分隔与版本前缀：`quality-probe-cache:v1`。

规则：

- key 保留实际档位。**禁止跨档复用**。Full 不能服务 Reachability 或 Playlist。
- `ffprobe_skipped` 或预算截断导致的“不完整测量”不得写入可复用缓存，也不得作为账本复用依据。它只能用于本次非分辨率判定。下次必须重新探测。
- 现有 `memo_fingerprint` 覆盖 URL、headers、代理、实际档位、`max_resolution_px`。新 key 不得退步。
- 运行内只读一次 `ffprobe_ready` 并传给所有探测。运行级签名与逐候选探测保持一致。
- 为每个输入字段添加 key 变化测试。至少覆盖：各超时、采样参数、ffprobe 参数、实际档位、`max_resolution_px`、headers 顺序/大小写、代理身份、解析脚本、`$` 截断。

### 11.3 值与命中语义

缓存值：

```text
CachedMeasurement {
  measurement: Measurement,
  mode: 实际档位,
  measured_at: 真实探测时间,
  capabilities: { reachability, playlist, speed, ffprobe },
  cached: true,
}
```

规则：

- 只缓存真实探测的完整测量。`probe_error` 永不入缓存。single-flight 可以共享在途结果。
- v1 不做负缓存。失败候选的重试由 pending 的 `awaiting_retry` 与退避控制。
- 命中条件：key 完全一致，且 `now - measured_at < probe_cache_ttl_secs`。TTL 用单调时钟计算。命中要求能力位覆盖本次所需档位。
- 命中后用当前规则重新判定：
  - 判定通过：使用缓存测量，标记 `cached=true`。
  - 判定失败（不可达、速率、延迟、分辨率等）：丢弃命中，立即做真实探测。真实探测结果写入账本并计入 guard 样本。缓存测量不得直接产生移出或拒绝。
  - 失败测量可以留在缓存中。它不能用于失败判定，只能在更宽松规则下用于通过判定。
- 命中不写账本，不改 `first_fail_at`，不推进 `next_check_at`。
- 若命中用于满足一次到期检查：`next_check_at` 从 `measured_at + interval_hours` 计算。不得从 `now` 计算。
- 结果行写 `measured_at` 与 `cached=true`。`checked_at` 是判定提交时间。
- 缓存复用的通过样本不计入 guard 的 `tested`/`removals`。移出判定必须使用真实探测。
- 手动 `bypass_cache=true`:
  - 跳过 ProbeCache 读取。
  - 跳过账本复用。
  - 不加入已有 single-flight 等待。发起独立真实探测。
  - 完成后写入或刷新缓存与账本。
  - 可用于“立即检测”和用户主动忽略缓存。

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
- 等待者语义：
  - 等待者拿到的是一次**真实探测**的结果。它可据此判定失败并执行移出，因为不是缓存。guard 样本按唯一真实测量计一次。
  - leader 的 `probe_error` 同样传给等待者。该结果不入缓存。
  - `bypass_cache=true` 的请求不加入等待者集合，也不成为等待者。
- leader 顺序：写 LRU（若可缓存）→ 移除在途条目 → 通知等待者。三步在同一临界区完成。避免新请求在空隙重复成为 leader。
- 在途条目记录 `epoch`。探测开始捕获 `epoch`。写缓存与通知前校验 `epoch`。清空或关闭时同时失效在途条目。
- LRU 使用短临界区或分片。命中更新访问顺序。写入时清理过期条目。`max_entries` 限制条目。错误文本截断到固定上限。
- 统计命中、未命中、过期、驱逐、single-flight 合并、手动绕过。在途合并算合并，不算命中。

### 11.5 安全与错误文本

- key 用 SHA-256 或带随机盐的 keyed hash。至少 128 位。加版本与域前缀。
- 规范化序列化保留鉴权身份。不要为了命中率剥离 Authorization、Cookie 或 URL token。
- 缓存值与账本测量不保存完整错误文本。只保存错误类别、HTTP 状态码与截断的错误摘要。去掉 URL 与 userinfo。
- 日志只输出不可逆 key 标识。不输出原 URL 与请求头。
- 不同代理、不同请求头、不同鉴权身份不得共享测量。

### 11.6 Host 缓存

- Host 键加入实际 host 探测档位、`max_resolution_px` 与全部 `ProbeLimits` 参数。使用与主缓存相同的身份规范化与哈希构造。
- Host 缓存保持规则级、轮次级。不跨运行持久化。不写入 URL 探测缓存。
- Host 合并发生在直接探测结果之后，按调用方规则应用。`host_cache=false` 的频道不能拿到 Host 合并结果。
- Host 合并结果不进入 single-flight 结果共享。频道 A 用 Host 缓存得到 leader 结果时，频道 B 不能等待并拿到这个合并结果。
- Host 合并得到的速率/延迟视为复用值：`cached=true`。失败判定需要真实探测。复用样本不计入 guard 的 `tested`/`removals`。
- Host 缓存命中与合并必须在任务/运行上下文中标记。跨 worker 不共享 Host 合并结果。
- `host_cache_key` 修正后，补充同 host 不同 `max_resolution_px`、不同 `timeout_secs`、重定向目标与 `host_cache` 开关混用的测试。

### 11.7 配置变更与失效

- 关闭缓存、`ttl=0` 或关闭质量：清空缓存并递增 `epoch`。同时失效在途结果。重新开启不复活旧条目。
- `max_entries` 调小：立即裁剪。
- 修改超时、ffprobe 超时、采样参数、规则：这些字段进入探测签名与 `rule_hash`。旧条目自然不命中。
- 源删除、转手工、停用、模式切换、免检变化：不整体清空其他源的正缓存。按源清理能定位的条目（按候选 URL 列表）；无法定位时依赖 TTL 自然过期。正缓存风险有限。
- 手动 bypass：见 §11.3。
- 配置快照：缓存策略每次从当前配置快照读取。运行中修改立即生效。

## 12. 配置变更、质量关闭与源生命周期

### 12.1 单一入口与锁所有权

- 外部配置写路径使用统一外层入口 `mutate_config_with_hook`：
  - 先取 `admission_lock`，再取 `write_lock`，再开 SQLite 事务。
  - 在事务内比较变更前后配置，执行 §12.2 的联动。
  - 提交后，在仍持有 `admission_lock` 时取消任务、清槽、调整缓存与 worker。回滚时不取消任务。
- 内部入口 `mutate_config_locked` 供已持有 `admission_lock` 的同步、worker、engine 使用。它不再取 `admission_lock`。
- 钩子不得重复取 `admission_lock` 或 `write_lock`。锁顺序固定为 `admission_lock → write_lock → 连接锁`。
- 覆盖路径：`PUT /api/panel/config`、源/分组/频道路由、导入与覆盖、备份恢复 `replace_config`、`reload`、CLI 导入/重载、启动回填。
- 现有 `mutate`/`save_config` 的内部调用改为上述入口之一。路由不得绕过钩子直接写库。

### 12.2 配置字段 → 处理矩阵

| 变更 | generation | pending | 账本 | 任务 | 其他 |
| --- | --- | --- | --- | --- | --- |
| 源 URL、上游名称/过滤、`group_map`、`merge_*`、`name_rules`、目标分组映射、`sync_follow`、频道 URL/删除/移动、源分组/频道质量规则映射 | +1 | **删除该源 pending** | 保留（频道 URL 变化导致指纹变化） | 取消该源任务 | `resync_due=now`，触发同步调度器立即同步 |
| 源删除、停用、模式切出 sync、转手工、`detach` | +1 | 删除 | 删除该源行 | 取消并清槽 | 清恢复标记 |
| 源 URL 替换、全量替换、导入、恢复 | 新 `incarnation`，generation=1 | 全部删除 | 全部删除 | 取消全部并清槽 | 重建源状态；`resync_due=now`；缓存递增 epoch |
| 源/分组/频道质量规则、全局 `[quality].rules`、探测档位、超时、采样、ffprobe 参数 | 受影响源 +1 | 保留，更新 `generation`、`next_due=now`、`attempts=0` | 保留（指纹变化不会命中） | 取消受影响运行中任务 | 重试时重新判定/探测 |
| 候选变为免检或质量全局关闭 | 按需 +1 | 无探测 flush 后清理 | 清理受影响源 | 取消并清槽 | 结果写 `admitted`、`measured_at=事件时间`、`cached=0` |
| 候选从免检恢复或质量重新开启 | 受影响源 +1 | 无 | 清理受影响源旧行 | 无批量入队 | 下一次同步/巡查按 `next_check_at` 处理 |
| `schedule`、`interval_hours`、`cron`、预算/时限/频道上限、保留期 | 不变 | 保留 | 按新参数计算到期 | 不取消 | 调度器重读配置 |
| `worker_count`、`concurrency`、`probe_concurrency` | 不变 | 保留 | 不变 | 不取消 | 调整 worker 池与信号量 |
| 缓存开关、TTL、容量 | 不变 | 保留 | 不变 | 不取消 | 清空/裁剪/续期见 §11.7 |
| 手动频道质量设置变更 | 不适用 | 不适用 | 不适用 | 不取消 | 下一轮手动检测或巡查生效 |

规则：

- `plan_hash` 由规划相关配置计算：源 URL、源模式、上游分组映射、名称规则、过滤、`sync_follow`、目标分组解析输入。
- 规则/探测编辑后，pending 行的 `candidate_fingerprint` 由当前规则与探测参数重新计算。old 指纹不再匹配账本。
- 质量全局关闭时，同步直接应用全量计划，不入队。已排队入口在切换时清理。
- 质量关闭时手动 `measure_only` 仍可运行：只测量，不改配置与 pending。切换时取消所有普通检测与准入任务；手动只测量任务允许继续并只写结果。
- 刷新 `probe_cache_enabled`/TTL/容量时，配置钩子直接调整 `ProbeCache`。关闭或 `ttl=0` 递增 `epoch`；容量调小立即裁剪。

### 12.3 质量关闭与免检 flush

- flush 在 `admission_lock` 事务内完成：
  - 走定向 apply，保持分组创建、同步标记、唯一 ID 语义。
  - 新候选直接新增。URL 变化直接更新 URL/字段/分组/键。
  - 结果写 `admitted`，`measured_at=事件时间`，`cached=0`，`next_check_at=事件时间 + interval`。
  - 不写账本，不做探测。
  - 清理 pending。
- 免检变化只 flush 受影响源的受影响候选。全部免检的源等同 flush。
- 质量关闭与手动只测量：见 §8.8、§10。

### 12.4 面板并发编辑

- 外部编辑走 `mutate_config_with_hook`，与 worker 提交在 `admission_lock` 上串行。
- 编辑频道 URL、删除频道、移动分组、关闭 `sync_follow`、切换免检：钩子更新或清理 pending，自增 generation。运行中任务在提交复核时丢弃。
- 编辑源规划字段：删除 pending，标记重新同步。旧 payload 不得重试。
- 全量替换/恢复：按 §12.2 重建所有源。备份额外恢复源状态时按启动回填处理。

## 13. 接口与界面

### 13.1 手动检测请求

保留现有 `scope` 与 `id` 字段，新增范围与参数：

| scope | 必填字段 | 语义 |
| --- | --- | --- |
| `all` | 无 | 全部源与手动频道 |
| `source` | `id=<source_id>` | 该源 |
| `group` | `id=<配置分组 gid>` | 配置分组（保持现有） |
| `channel` | `id=<gid/cid>` | 配置频道（保持现有） |
| `source_group` | `source=<source_id>` + `group=<上游分组名>` | 源内上游分组 |
| `source_channel` | `source=<source_id>` + `key=<source_key>` | 源内稳定键 |

规则：

- 所有字段先 trim。空值、超长、NUL 返回 400。`source_group` 与 `source_channel` 不得与旧 `id` 混用。
- 请求增加可选 `bypass_cache`，默认 `true`。手动“立即检测”默认真实探测并绕过账本与缓存。可显式传 `false` 复用通过测量。
- 范围校验纳入 pending：
  - `scope_exists`：源存在；上游分组在物化频道或 pending 中；`source_key` 在物化频道、pending `existing_key` 或 `planned_key` 中。
  - `scope_has_active`：范围内存在未免检的物化频道或 pending 候选。只有 pending 新候选的范围有效。
- 响应保留 `run_id`、`queued`（数字，前方排队数，0 表示立即作为活动运行）、`measure_only`。增加 `position`、`parent_run_id`、`bypass_cache`。
- 手动请求不再返回 Busy。已有运行或父运行时进入排队。取消接口可取消排队中的手动运行。

### 13.2 运行注册表与取消

- 单一 `RunState` 改为父运行注册表。查询响应保留旧字段（`run_id`、`phase`、`tested`、`admitted`、`removed`、`rejected`、`skipped`、`hidden`、`bytes` 等），并增加：
  - `state`: `queued|active|paused|done|cancelled|failed`
  - `children`: 子任务列表与计数（按槽）
  - `queue_position`、`queued_secs`
  - `real_probes`、`cache_reused`、`host_reused`
- `run_id` 查询覆盖排队、运行、暂停、终态。终态保留一段时间（例如 1 小时或最近 64 个），过期返回 404。
- `cancel` 请求支持可选 `run_id`。无 `run_id` 时取消当前活动或暂停的手动父运行。取消只作用于父运行的子任务。不取消准入任务。取消排队中的父运行只移除队列项。
- 周期父运行只在全部子任务终态后写 `last_run_at` 与 `next_run_at`。手动运行只写 `last_run_id` 与摘要，不改周期字段。
- 运行摘要增加真实探测数、缓存复用数、Host 复用数、排队等待时间。
- 列表与来源页显示 `queued`、`gating`、`paused`、`done`、队列位置与子任务进度。

### 13.3 结果与状态

- 结果接口与结果页返回 `measured_at`、`cached`、`attempts`、`source_generation`。
- 缓存统计接口返回：条目数、命中、未命中、过期、驱逐、single-flight 合并、手动绕过、epoch。
- 来源状态：`gate_phase` 增加 `queued`。显示队列与当前任务。
- 可观测性：结构化日志与指标至少包括：
  - 队列长度、等待时间分布、运行中槽数。
  - 每任务真实探测数、字节、耗时、截断原因。
  - 缓存命中/未命中/过期/驱逐/合并/绕过。
  - guard 触发次数、held/removal_paused 数。
  - pending 最老 age、pending/ledger/result 行数。
  - SQLite 写失败次数、`status.json` 写失败次数、worker panic/重建次数、租约回收次数。
- 验收指标：1 vCPU / 128 MB 下常驻内存有上限；队列正文预算生效；无界增长检查（pending、ledger、WAL）可关闭；worker 崩溃可恢复。

### 13.4 规则页与前端

- 「运行参数」增加：工作线程、检测缓存开关/成功缓存/最大条目。提示见 §10。
- 校验并发提示改为全局并发。场景预设不改 worker、缓存与回滚开关。预设摘要的并发标注“全局并发”。
- 规则页与来源页增加订阅源、上游源分组、源频道范围入口。发送 §13.1 字段。
- 手动检测对话框增加“忽略缓存”选项。默认勾选。
- 结果页显示缓存复用标记与真实测量时间。
- 概览页显示队列、运行中任务与缓存统计。
- 沿用现有自研组件与设计令牌。不新增组件库。

## 14. 迁移、分期与回滚

### 14.1 数据迁移

- 新表用幂等 `CREATE TABLE IF NOT EXISTS` 加入 `src/db.rs::init_schema`。
- `quality_results` 加列：`measured_at`、`cached`、`source_generation`、`attempts`、`guard_scope`。使用增量迁移。显式回填：
  - `measured_at = checked_at`
  - `cached = 0`
  - `source_generation = 0`
  - `attempts = 0`
  - `guard_scope = 'source'`
- `quality_source_state` 首次启动为现有源补行。generation 从 1 起。
- 清理不匹配的 pending/ledger。`payload_version` 不支持时删除并标记源重新同步。
- 旧配置用 serde 默认值加载。删除的负缓存字段不保留。
- 分期上线时，首期不写入 pending 的路径必须保持旧语义。见 §14.2。

### 14.2 分期与消费者

1. **基础期**：表结构、迁移、账本、源状态、结果字段、apply hold helper、提交复核、统一配置钩子、`engine` 释放 `admission_lock`（只提交段持锁）并跳过 pending 身份、启动回填。默认 `queue_enabled=false`：同步仍走旧门控，不写 pending。此时 pending/账本表为空。
2. **队列期**：派发器、worker、pending 状态机、到期扫描、替换映射、All 父子任务与 guard 聚合、重启恢复、周期/手动检测入队、多 worker。切换同步到队列。默认 `queue_enabled=true`。
3. **缓存期**：`ProbeCache`、single-flight、配置与统计、手动 bypass、Host 缓存修正。缓存默认 false。测试通过后翻为 true。
4. **范围期**：`source_group`、`source_channel` 后端范围与前端入口、上游分组/源键匹配、队列范围展示。

规则：

- 第 1 期不得写 pending 而没有消费者。`queue_enabled=false` 时只保留表结构。
- 第 1 期必须完成 `engine::run` 改为只在提交段持 `admission_lock`，否则后续队列提交会被旧周期任务挡住。
- 第 2 期切换前，旧同步门控与队列不能同时处理同一源。通过 `queue_enabled` 互斥。

### 14.3 降级与回滚

- `quality.queue_enabled=false` 时：
  - 取消全部队列任务与父运行。
  - 用 pending payload 无探测 flush，清理 pending。
  - 同步回到旧门控路径。质量调度回到 `engine`（已改为提交段持锁）。
  - 缓存清空并递增 epoch。
  - 账本保留，但旧路径不读取。重新启用时只复用通过类且未到期条目（按当前 interval）。
- 稳定一个版本后删除 `queue_enabled` 与旧门控路径。
- 旧版本二进制回滚不支持新表与新列。回滚二进制前需先完成数据库备份与配置导出。设计上不回滚数据库结构；旧二进制会忽略新表。文档需说明。

## 15. 测试边界

必须覆盖：

- apply hold：阶段一空组、阶段二+五组合（重复 `source_key` 防护）、阶段三 hold、阶段四、阶段六、URL 变化换组、键迁移、被拒新候选空组回收、`source_removed` 不误报。
- 替换映射：URL+改名、URL+`tvg-id`、无 `tvg-id` 且空名称、歧义保守保留旧频道。
- 同步提交：单一入口、一次同步只增一次代次、无变化同步不增代次、`plan_hash`、pending 整体替换、事务内重新规划、旧 payload 不重试。
- 配置联动：§12.2 每行矩阵；规则/探测编辑后 pending 保留并重试；规划编辑删除 pending 并重同步；调度/worker/缓存编辑不取消任务；全量替换重建 `incarnation`；源删除/停用/转手工/免检清理 pending 与账本。
- 锁与可重入：`mutate_config_with_hook` 顺序、同步/worker 内部入口不重复取锁、路由不绕过钩子、提交后取消。
- pending 与扫描：`awaiting_probe` 租约续租与到期回收、`admission_sync` 不被 retry 替换、扫描跳过忙槽、`attempts` 递增与归零、退避 60→120→…、`held` 退避、`guard_scope='all'` 合成父任务、截断/让出/超时剩余行回队、扫描不与准入竞争。
- 队列与调度：同槽串行、槽键手动频道、父运行串行、手动排队与同范围替换、暂停/恢复、优先级与老化、重试不饿死巡查、手动让出、CAS 回写、worker panic/重建、worker 扩缩、硬超时。
- 并发：单源并发探测达到 `concurrency`、全局信号量封顶、`concurrency` 热调整、采样内存 8 MiB、正文 16 MiB 预算与 lazy、128 MB 验收。
- 提交复核：规则/模式/质量/豁免/身份/URL/键迁移/`plan_hash`/代次；复核失败的确定性去向；同 `source_id` 新候选存在性；无 verdict 与测量行共存。
- guard：整源/All 聚合、事务内复核后重算、失效样本剔除、所有转移组合（url_change 通过+guard、新失败+guard、probe_error 批量语义）、缓存/Host 复用不计入、物化频道 `removal_paused` 重试、held 重试 guard 范围。
- 结果行：每种 action 的 `measured_at`/`cached`/`next_check_at`、upsert 排序、`source_removed` 排除 hold、迁移回填、手动频道 generation 0。
- 重启：启动回填/补 `incarnation`、不匹配清理、`payload_version` 不支持、崩溃窗口、恢复退避持久化、`last_try` 不推迟恢复、完成源不碰、测量行复用、失败账本不直接移出、interval 修改后到期重算。
- 账本治理：保留期裁剪、pending 引用保护、分批删除、源删除/免检清理、同 id 重建隔离、索引命中。
- 缓存：每个 key 输入变化（含解析脚本、ffprobe 预算跳过、`max_resolution_px`、headers 顺序/大小写、代理、`$`）、禁止跨档、正/失败命中、失败绕过真实探测、`bypass_cache` 绕过账本与 single-flight、等待者真实样本语义、leader `probe_error`、LRU/驱逐/过期、epoch 与在途失效、`max_entries` 裁剪、Host 合并隔离与 key、源删除不整体清空、日志/错误文本脱敏。
- 接口：旧 scope 兼容、新 `source_group`/`source_channel`、字段校验、pending-only 范围存在与活跃、`queued`/`position`、排队手动取消、`run_id` 被替换查询、终态保留、`bypass_cache` 默认、response 字段兼容。
- 自动化与可观测：缓存统计、运行摘要真实/复用计数、状态节流、崩溃恢复计数、验收指标。

## 16. 对抗评审吸收

第一轮队列/多 worker 评审（结论：需修改）的阻断项：

| 评审项 | 吸收位置 |
| --- | --- |
| pending 身份与旧 `source_key` 脱节 | §6.1、§7.2 |
| apply hold 覆盖全部阶段 | §7.2 |
| guard 分片/多 worker 失效 | §8.4 |
| 提交复核缺 mode/质量/规则/豁免/generation | §8.6、§12 |
| pending 必须进 SQLite 同事务 | §6.1、§7.1、§12 |
| 每源任务队列、All 父子任务、`last_run_at` | §8.1、§13.2 |
| pending 生命周期与重试 | §8.5 |
| 巡查、移出、结果复核读 pending | §8.4、§8.6 |
| worker 取消、panic、超时、CAS、公平 | §8.2 |
| 父 RunState 注册表 | §8.1、§13.2 |
| 启动恢复与账本清理 | §9 |
| 统一配置变更钩子与同 id 重建 | §12 |

第一轮缓存评审的严重项：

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
| 多个父运行与去重键冲突 | §8.1、§13.2 |
| 账本 `status=measured` 的事务边界 | §6.2、§8.2、§9.3 |

第二轮后端正确性评审（结论：需修改）的阻断与高项：

| 评审项 | 吸收位置 |
| --- | --- |
| hold 阶段二/五产生重复键与未探测新增 | §7.2 |
| 扫描器与准入任务 30 秒活锁 | §8.1、§8.9、§6.1 |
| 规划编辑后旧 payload 重试 | §12.2、§6.1 `plan_hash` |
| 复核失败无确定性去向 | §8.6 |
| generation 所有权与 pending.generation | §6.3、§12.2 |
| URL 变化伴键变化/改名过早移出 | §7.1 替换映射 |
| All guard 提交中途失效绕过 | §8.4（事务内复核后重算） |
| `attempts` 持久化与重启重置 | §6.1、§6.2、§8.5 |
| `bypass_cache` 与账本/间隔重算 | §8.5、§11.3、§6.2 |
| 手动检测全量语义与手动频道 | §8.8、§8.1、§13.1 |
| Host 缓存与 single-flight 泄漏 | §11.6 |
| 缓存 epoch 与在途竞态 | §11.4、§11.7 |
| guard 转移表组合缺失 | §8.4、§8.5 |
| 配置钩子锁死锁 | §12.1 |
| 质量关闭与 measure_only | §8.6、§8.8、§12.3 |
| 升级补 `incarnation` 与全量替换重建 | §9.1、§12.2、§14.1 |
| 指纹裸拼接碰撞 | §6.2（长度前缀编码） |
| 每次同步增代次打断检测 | §6.3（仅变化时增） |
| 结果迁移与旧行回填 | §6.4、§14.1 |
| 账本错误文本脱敏 | §6.2、§11.5 |

第二轮优化评审的必须改项：

| 评审项 | 吸收位置 |
| --- | --- |
| 配置字段 → 处理矩阵 | §12.2 |
| 同步自提交与钩子冲突、单一入口 | §7.1、§12.1 |
| 手动检测与手动频道 | §8.8、§13.1 |
| 单源并发、时间片、抢占、重试优先级 | §8.2、§8.1 |
| 128 MB 正文预算 | §6.5、§7.1 |
| 重试字段、扫描竞态、结果清理 | §6.1、§6.2、§8.9、§9.4 |
| All 父任务两阶段与 held 重试范围 | §8.4、§8.5、§8.9 |
| 结果 upsert 与迁移 | §6.4 |
| 范围 API、pending-only 校验、运行/取消语义 | §13.1、§13.2、§8.7 |
| 缓存剩余歧义（解析脚本、ffprobe 预算、bypass、Host、源删除、TTL 约束） | §11.2、§11.3、§11.4、§11.6、§11.7、§10 |
| 启动回填、payload 版本、分期消费者、engine 锁、回滚开关 | §9.1、§6.1、§14.1、§14.2、§14.3 |
| apply 细节（换组空组、拒绝后空组、source_removed） | §7.2 |

## 17. 设计决定与可调整项

以下由设计决定，不再留空：

1. URL 变化判定失败按现有语义移出频道。`probe_error` 与 guard 暂停保留旧 URL 与 pending。若产品希望失败也保留旧 URL，只改 §8.5 该行与结果动作。
2. 质量关闭时保留手动 `measure_only` 行为。定时与准入任务不探测。pending 无探测 flush。
3. All 的 guard 采用父任务全局聚合，成员变更在单一事务提交。
4. 手动“立即检测”默认 `bypass_cache=true`，绕过缓存、账本复用与 single-flight。请求可显式关闭。前端默认勾选“忽略缓存”。
5. 同一时刻只允许一个活动检测父运行。排队中的手动请求在子任务边界暂停周期父运行。运行中子任务完成当前批次后让出。
6. 单源任务内允许并发探测，受全局 `concurrency` 封顶。
7. `held` 重试保持原 guard 范围：`guard_scope=source` 按源重试，`guard_scope=all` 聚合成合成 All 父任务重试。
8. `admission_sync` 与 `admission_retry` 使用不同任务键。重试不替换同步任务。
9. 缓存默认值与开关：队列首版默认关闭。缓存阶段完成 §11 修复与测试后改默认开启。若同版本发布完整缓存，可直接默认开启。
10. 过渡期保留 `quality.queue_enabled` 回滚开关。稳定一个版本后删除旧路径。

可调整项（若产品有不同偏好）：

- 失败是否移出旧频道（见 1）。
- 质量关闭时是否允许手动只测量（见 2）。
- 手册“立即检测”是否默认绕过缓存（见 4）。

## 18. 参考

- `docs/design/11-subscription-sync.md`
- `docs/design/13-availability-and-speedtest.md`
- `docs/design/14-quality-admission-product.md`
- `docs/design/15-quality-admission-function.md`
- `docs/design/16-quality-admission-system.md`
- `src/subscription.rs`：`sync_locked`、`plan`、`apply`、`pair_source_channels`、`stable_key`
- `src/quality/gate.rs`：`select_targets`、`filter_plan`、`decide`、`RunMemo`
- `src/quality/engine.rs`：`run`、`due_targets`、`decide`
- `src/quality/state.rs`：`RunState`、`RunScope`
- `src/state.rs`：`mutate_admission`、`commit_quality_results`、`AppState`、`reload_from_db`
- `src/source_cache.rs`：`SourceCache::update_status`
- `src/http/routes/quality.rs`、`src/http/routes/panel.rs`、`src/http/routes/groups.rs`、`src/http/routes/playlist.rs`、`src/http/routes/backup.rs`
- `docs/superpowers/specs/2026-12-12-quality-exemption-address-key-design.md`

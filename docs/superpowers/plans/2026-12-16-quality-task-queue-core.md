# 质量任务队列核心与同步解耦 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 把订阅同步与质量检测解耦。同步只提交立即部分。延迟候选进入 SQLite pending 与内存队列。单派发器与 worker 池执行探测、判定与提交。覆盖配置联动、重启恢复与接口。

**Architecture:** 新增 `quality_pending`、`quality_ledger`、`quality_source_state` 与 `quality_results` 扩展列，作为事务事实源。`src/quality/` 新增 `identity`、`task_store`、`queue`、`worker`、`commit`、`hooks`。同步、周期检测、手动检测统一生产任务。单槽任务自提交。多槽父运行聚合样本后用一个事务提交。`quality.queue_enabled=false` 保留旧门控与旧引擎作为回滚路径。

**Tech Stack:** Rust 2021（库 crate `tv_buddy`）、tokio、rusqlite（单共享连接 `SharedConn`）、axum 0.7、serde / serde_json、sha2、uuid、async-trait、futures-util。不新增依赖。

**Spec:** `docs/superpowers/specs/2026-12-15-quality-task-queue-design.md`（§1–§9、§12–§14）。缓存与范围见第二份计划 `2026-12-16-quality-task-queue-cache-and-scopes.md`。

## Global Constraints

- 不新增 crate 或前端依赖。单元测试写在模块内 `#[cfg(test)] mod tests`。
- 锁顺序固定：`admission_lock → write_lock → 连接锁`。不得反向取锁。不得持 SQLite 连接锁跨 `.await`。
- 测量账本行用只拿连接锁的独立短事务。verdict、配置、结果、pending、源状态用同一事务提交。
- 延时候选在判定通过前不得出现在配置与输出中。`sync_follow=false` 的既有频道只测量。
- 不改变既有判定阈值、规则继承、速率映射、同步配对与分组语义。
- 新字段默认值、范围、退避值按 Spec §10、§8.2、§8.5 精确取值：`worker_count` 默认 2、范围 1–32；退避 60 秒起、2 倍递增、上限 3600 秒；租约 180 秒；硬超时 600 秒；正文预算 16 MiB。
- 注释与文档用中文。遵守 80% ASD-STE100：短句、主动语态、一句一个意思。
- 每个任务结束前运行 `cargo fmt --check`、`cargo clippy --all-targets`、`cargo test`，全部通过。

## Review Focus

- **旧代次提交**：新同步提交后，旧任务仍尝试写配置、结果或 pending。期望：复核丢弃。配置不出现重复 `source_key`，旧 URL 不覆盖新 URL。
- **保护与聚合**：All 或多源父任务探测后被配置编辑打断。期望：事务内复核剔除失效样本并重算 guard。触发 guard 时任何源都不改成员。
- **崩溃恢复**：立即提交后未入队、测量写入后未判定、判定提交前崩溃。期望：不丢 pending。已通过候选不重探。失败账本不直接移出频道。
- **锁与配置编辑**：路由配置写入、worker 提交、同步提交同时发生。期望：无死锁。规划字段编辑后旧 payload 不重试，并触发重新同步。
- **资源上限**：1 vCPU / 128 MB、采样 8 MiB、全局 `concurrency`、正文 16 MiB。期望：超预算丢弃正文并置 lazy。总并发不超限。

---

## 文件结构

- `src/db.rs`：三张新表与索引、`quality_results` 扩列与回填。
- `src/config/model.rs`、`src/config.rs`：`worker_count`、`queue_enabled`。
- `src/quality/identity.rs`（新）：长度前缀指纹、`PendingKind`、`plan_hash`、错误文本脱敏。
- `src/quality/task_store.rs`（新）：pending / ledger / source state 读写与原语、`PendingPayload`、`StoredMeasurement`。
- `src/quality/store.rs`：结果字段与排序 upsert。
- `src/subscription.rs`：`HoldSet`、替换映射、定向 apply helper、队列路径 `split_plan` / `sync_commit`。
- `src/quality/queue.rs`（新）：槽、任务键、优先级、正文预算、父运行、运行注册表快照。
- `src/quality/worker.rs`（新）：`ProbeRuntime`、worker 池、任务执行、探测批次。
- `src/quality/commit.rs`（新）：复核、guard、转移表、单槽与父任务提交。
- `src/quality/hooks.rs`（新）：配置变更分类与联动矩阵。
- `src/state.rs`：新字段、`mutate_config_with_hook`、`mutate_config_locked`、旧方法包装。
- `src/quality/engine.rs`、`src/quality/schedule.rs`、`src/quality/state.rs`：旧路径调整与新调度。
- `src/http/routes/quality.rs`、`src/source_cache.rs`：接口、取消、结果与状态字段、进度节流。
- 路由与 `src/reload.rs`、`src/epg_rules.rs` 等调用点：改用统一写入口。

## 公共类型

以下名字与签名在对应任务创建。后续任务只能按此引用。

```rust
// src/quality/identity.rs
pub const PENDING_PAYLOAD_VERSION: u32 = 1;
pub enum PendingKind { New, UrlChange }
pub fn candidate_fingerprint(input: &FingerprintInput<'_>) -> String;
pub fn identity_key(kind: PendingKind, planned_key: &str, existing_key: &str) -> &str;
pub fn plan_hash(config: &Config, source: &PlaylistSource) -> String;

// src/quality/task_store.rs
pub enum PendingState { AwaitingProbe, AwaitingRetry, Held }
pub enum GuardScope { Source, All }
pub enum LedgerStatus { Measured, Admitted, Kept, Rejected, Removed, Held, RemovalPaused, Skipped }
pub struct PendingRow { /* 见 Task 4 */ }
pub struct NewPending { /* 见 Task 4 */ }
pub struct SourceState { /* 见 Task 4 */ }
pub struct LedgerRow { /* 见 Task 4 */ }
pub struct StoredMeasurement { /* 见 Task 4 */ }
pub struct PendingPayload { pub channel: PlannedChannel, pub group: PlannedGroup }
pub const LEASE_SECS: i64 = 180;
pub fn retry_backoff_secs(attempts_after_increment: u32) -> u64;

// src/quality/queue.rs
pub enum SlotKey { Source(String), ManualChannel { gid: String, cid: String } }
pub enum TaskKind { AdmissionSync, AdmissionRetry, Detect }
pub enum TaskKey { AdmissionSync(SlotKey), AdmissionRetry(SlotKey), Detect { slot: SlotKey, scope: String, run_id: String } }
pub enum TaskPriority { AdmissionRetry, Detect, AdmissionSync, Manual }
pub struct CancelFlag(Arc<AtomicBool>);
pub struct Task { /* 见 Task 7 */ }
pub struct TaskStats { /* 见 Task 7 */ }
pub struct SampleSummary { /* 见 Task 7 */ }
pub struct TaskReport { /* 见 Task 7 */ }
pub struct DispatchedTask { pub task: Task }
pub enum FinishOutcome { /* 见 Task 7、Task 8 扩展 */ }

// src/quality/worker.rs
pub struct ProbeRuntime;
pub struct TaskGroupBudget;
#[async_trait::async_trait] pub trait Prober: Send + Sync { async fn probe(&self, state: &Arc<AppState>, request: ProbeRequest) -> CandidateOutcome; }
pub struct WorkItem { /* 见 Task 10 */ }
pub struct ProbeOutcome { /* 见 Task 10 */ }

// src/quality/commit.rs
pub async fn commit_single(state: &Arc<AppState>, task: &Task, samples: &[SampleSummary], stop: StopReason, now: i64) -> TaskReport;
pub async fn commit_parent(state: &Arc<AppState>, run_id: &str, now: i64) -> TaskReport;
```

---

### Task 1: 表结构、迁移与运行参数

**Files:**
- Modify: `src/db.rs`（`init_schema`、新 `backfill_quality_results`、测试）
- Modify: `src/config/model.rs`（`QualityCfg`、`Default`）
- Modify: `src/config.rs`（`validate_quality`、测试）

**Interfaces:**
- Consumes: 无。
- Produces: Spec §6.1–§6.4 的表与列；`QualityCfg.worker_count: u32`（默认 2）、`QualityCfg.queue_enabled: bool`（本任务默认 `false`；Task 14 改为 `true`）；`fn backfill_quality_results(conn: &Connection) -> Result<()>`。

- [ ] **Step 1: 写失败测试（库结构与迁移）**

在 `src/db.rs::tests` 添加：

```rust
#[test]
fn quality_queue_schema_created() {
    let dir = temp_dir();
    let conn = connect(&dir.join("db.sqlite")).expect("打开");
    let conn = conn.lock().expect("锁");
    for table in ["quality_pending", "quality_ledger", "quality_source_state"] {
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?1",
                [table],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 1, "缺表 {table}");
    }
    for index in [
        "quality_pending_identity",
        "quality_pending_due",
        "quality_pending_source",
        "quality_ledger_prune",
    ] {
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index' AND name = ?1",
                [index],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(count, 1, "缺索引 {index}");
    }
}

#[test]
fn quality_results_columns_added_and_backfilled() {
    let dir = temp_dir();
    let path = dir.join("legacy.sqlite");
    {
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TABLE quality_results (
                key TEXT PRIMARY KEY NOT NULL, scope TEXT NOT NULL,
                source_id TEXT NOT NULL DEFAULT '', source_key TEXT NOT NULL DEFAULT '',
                gid TEXT NOT NULL DEFAULT '', cid TEXT NOT NULL DEFAULT '', name TEXT NOT NULL DEFAULT '',
                target_group TEXT NOT NULL DEFAULT '', url_hash TEXT NOT NULL DEFAULT '',
                action TEXT NOT NULL, reason TEXT NOT NULL, ok INTEGER NOT NULL DEFAULT 0,
                delay_ms INTEGER, speed_kib INTEGER, width INTEGER, height INTEGER,
                http_status INTEGER, checked_at INTEGER NOT NULL,
                next_check_at INTEGER NOT NULL DEFAULT 0, first_fail_at INTEGER,
                rule_hash TEXT NOT NULL DEFAULT '', run_id TEXT NOT NULL DEFAULT '',
                updated_at_ms BIGINT NOT NULL, url TEXT NOT NULL DEFAULT ''
            );
            INSERT INTO quality_results (key, scope, action, reason, checked_at, updated_at_ms)
            VALUES ('k1', 'sync', 'admitted', 'pass', 100, 1);",
        )
        .unwrap();
    }
    let conn = connect(&path).unwrap();
    connect(&path).expect("重复打开幂等");
    let conn = conn.lock().unwrap();
    let row: (i64, i64, i64, i64, String) = conn
        .query_row(
            "SELECT measured_at, cached, source_generation, attempts, guard_scope
             FROM quality_results WHERE key = 'k1'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)),
        )
        .unwrap();
    assert_eq!(row, (100, 0, 0, 0, "source".into()));
}
```

在 `src/config.rs` 测试模块添加：

```rust
#[test]
fn quality_runtime_defaults_and_bounds() {
    let config = crate::config::model::Config::default();
    assert_eq!(config.quality.worker_count, 2);
    assert!(!config.quality.queue_enabled);
    let mut bad = config.clone();
    bad.quality.worker_count = 0;
    assert!(crate::config::validate(&bad).is_err());
    bad.quality.worker_count = 33;
    assert!(crate::config::validate(&bad).is_err());
    bad.quality.worker_count = 32;
    assert!(crate::config::validate(&bad).is_ok());
}
```

- [ ] **Step 2: 运行测试确认失败**

Run: `cargo test quality_queue_schema_created && cargo test quality_results_columns_added_and_backfilled && cargo test quality_runtime_defaults_and_bounds`
Expected: 编译失败或断言失败（缺表、缺字段）。

- [ ] **Step 3: 实现表结构、迁移与配置字段**

在 `src/db.rs::init_schema` 加入 Spec §6.1、§6.2、§6.3 的三段 `CREATE TABLE IF NOT EXISTS` 与索引。按 Spec 逐字使用列名、类型与默认值。`quality_results` 建表语句补列：

```sql
measured_at INTEGER,
cached INTEGER NOT NULL DEFAULT 0,
source_generation INTEGER NOT NULL DEFAULT 0,
attempts INTEGER NOT NULL DEFAULT 0,
guard_scope TEXT NOT NULL DEFAULT ''
```

在 `init_schema` 的 `execute_batch` 后调用 `ensure_column` 补五列。`measured_at` 声明为 `INTEGER`（可空）。随后调用 `backfill_quality_results(conn)?`。函数执行：

```sql
UPDATE quality_results
SET measured_at = checked_at, cached = 0, source_generation = 0,
    attempts = 0, guard_scope = 'source'
WHERE measured_at IS NULL
```

`QualityCfg` 增加 `worker_count` 与 `queue_enabled`。`Default` 设 `worker_count: 2`、`queue_enabled: false`。`validate_quality` 拒绝 `worker_count` 不在 `1..=32`，错误文案 `quality.worker_count 必须在 1–32 之间`。

- [ ] **Step 4: 运行测试确认通过**

Run: `cargo test db::tests && cargo test config::tests::quality_runtime_defaults_and_bounds`
Expected: PASS。

- [ ] **Step 5: 提交**

```bash
git add src/db.rs src/config/model.rs src/config.rs
git commit -m "feat: add quality queue schema and runtime config fields"
```

---

### Task 2: 身份指纹、计划哈希与探测签名

**Files:**
- Create: `src/quality/identity.rs`
- Modify: `src/quality/mod.rs`
- Modify: `src/quality/admission.rs`（`ProbeSignature`、`rule_hash`、测试）

**Interfaces:**
- Consumes: Task 1 的配置字段。
- Produces:
  - `pub const PENDING_PAYLOAD_VERSION: u32 = 1;`
  - `pub enum PendingKind { New, UrlChange }`，含 `as_str` / `parse`。
  - `pub struct FingerprintInput<'a> { pub source_id, incarnation, identity_key, canonical_url, headers_digest, proxy_digest, rule_hash, probe_fingerprint: &'a str }`
  - `pub fn candidate_fingerprint(input: &FingerprintInput<'_>) -> String`
  - `pub fn identity_key(kind: PendingKind, planned_key: &str, existing_key: &str) -> &str`
  - `pub fn plan_hash(config: &Config, source: &PlaylistSource) -> String`
  - `pub fn encode_length_prefixed(fields: &[&[u8]]) -> Vec<u8>`
  - `pub fn sha256_hex(bytes: &[u8]) -> String`
  - `pub fn sanitize_error_text(text: &str) -> String`
  - `ProbeSignature` 增加 `timeout_secs`、`speed_timeout_secs`、`max_playlist_kb`、`ffprobe_timeout_secs`、`max_ffprobe_per_run`；`rule_hash` 前缀改为 `tvb-quality-rules-v3\0` 并纳入这些字段。

- [ ] **Step 1: 写失败测试**

`src/quality/identity.rs` 测试：

```rust
#[test]
fn fingerprint_uses_length_prefix_boundaries() {
    let mk = |source_id: &str, incarnation: &str| FingerprintInput {
        source_id, incarnation, identity_key: "k", canonical_url: "http://a/1",
        headers_digest: "", proxy_digest: "", rule_hash: "r", probe_fingerprint: "p",
    };
    assert_ne!(candidate_fingerprint(&mk("ab", "c")), candidate_fingerprint(&mk("a", "bc")));
}

#[test]
fn fingerprint_changes_with_every_field() {
    let fp = |v: [&str; 8]| candidate_fingerprint(&FingerprintInput {
        source_id: v[0], incarnation: v[1], identity_key: v[2], canonical_url: v[3],
        headers_digest: v[4], proxy_digest: v[5], rule_hash: v[6], probe_fingerprint: v[7],
    });
    let base = ["s", "i", "k", "u", "h", "p", "r", "f"];
    let first = fp(base);
    for index in 0..8 {
        let mut changed = base;
        changed[index] = "changed";
        assert_ne!(fp(changed), first, "字段 {index} 未进入指纹");
    }
}

#[test]
fn identity_key_selects_by_kind() {
    assert_eq!(identity_key(PendingKind::New, "planned", "existing"), "planned");
    assert_eq!(identity_key(PendingKind::UrlChange, "planned", "existing"), "existing");
}

#[test]
fn plan_hash_tracks_planning_fields_only() {
    let config = Config::default();
    let mut source = PlaylistSource::default();
    source.id = "s1".into();
    source.url = "http://up/list.m3u".into();
    let base = plan_hash(&config, &source);
    let mut quality_only = config.clone();
    quality_only.quality.rules.min_speed_mib = 9.0;
    quality_only.quality.interval_hours = 12;
    assert_eq!(plan_hash(&quality_only, &source), base);
    let mut url = source.clone();
    url.url = "http://up/other.m3u".into();
    assert_ne!(plan_hash(&config, &url), base);
    let mut mapped = source.clone();
    mapped.group_map.insert("新闻".into(), "资讯".into());
    assert_ne!(plan_hash(&config, &mapped), base);
}

#[test]
fn error_text_is_redacted_and_bounded() {
    let clean = sanitize_error_text("connect http://user:secret@host/a?token=abc timeout");
    assert!(!clean.contains("user:secret"));
    assert!(!clean.contains("token=abc"));
    assert!(clean.chars().count() <= 160);
}
```

`src/quality/admission.rs` 测试：

```rust
#[test]
fn rule_hash_includes_all_probe_limits() {
    let config = Config::default();
    let base = rule_hash(&EffectiveRules::default(), &ProbeSignature::from_config(&config, true));
    for mutate in [
        Box::new(|c: &mut Config| c.quality.timeout_secs += 1) as Box<dyn Fn(&mut Config)>,
        Box::new(|c| c.quality.speed_timeout_secs += 1),
        Box::new(|c| c.quality.max_playlist_kb += 1),
        Box::new(|c| c.quality.ffprobe_timeout_secs += 1),
        Box::new(|c| c.quality.max_ffprobe_per_run += 1),
    ] {
        let mut changed = config.clone();
        mutate(&mut changed);
        assert_ne!(rule_hash(&EffectiveRules::default(), &ProbeSignature::from_config(&changed, true)), base);
    }
}
```

- [ ] **Step 2: 运行测试确认失败**

Run: `cargo test identity::tests && cargo test rule_hash_includes_all_probe_limits`
Expected: FAIL（模块或字段不存在）。

- [ ] **Step 3: 实现指纹与签名**

实现 `identity.rs`：

- `encode_length_prefixed`：每段写入 `(len as u64).to_le_bytes()`，再写字节。
- `candidate_fingerprint`：按 Spec §6.2 顺序编码，前缀 `quality-ledger:v1`。
- `plan_hash`：用 `serde_json::to_vec` 序列化私有投影结构，字段包括：`source` 的 `id`、`url`、`mode`、`group_map`、`group_mode`、`merge_group`、`unlisted_groups`、`include`、`exclude`、`group_include`、`group_prefix`、`position`、`max_channels`、`merge_into`、`merge_new`、`name_rules`、`channel_overrides`；`config.playlist` 的 `global_exclude`、`name_rules`；与该源相关的分组（含该源频道的组或 `merge_into` 引用的组）的 `id`、`name`、`origin`、`source_id`、`source_group` 与本源频道 `[id, source_id, source_key, sync_follow, url]`。其他源的频道/分组编辑不得改变本源的 `plan_hash`。前缀 `tvb-plan-hash-v1`。不得包含 `quality*`、调度、缓存、worker 字段。
- `sanitize_error_text`：移除 `scheme://...` 形式的 URL 段，折叠空白，截断到 160 字符。

`admission.rs`：`ProbeSignature::from_config` 补五个字段。`rule_hash` 用 `to_le_bytes` 写入新字段，并更新前缀。

- [ ] **Step 4: 运行测试确认通过**

Run: `cargo test identity::tests && cargo test admission::tests::rule_hash_includes_all_probe_limits`
Expected: PASS。

- [ ] **Step 5: 提交**

```bash
git add src/quality/identity.rs src/quality/mod.rs src/quality/admission.rs
git commit -m "feat: add quality identity fingerprints and complete probe signature"
```

---

### Task 3: 结果模型扩展与排序 upsert

**Files:**
- Modify: `src/quality/store.rs`
- Modify: 所有构造 `QualityResult` 的位置（`src/quality/gate.rs`、`src/quality/engine.rs`、`src/http/routes/*.rs`、`src/subscription.rs` 等，由编译器指出）

**Interfaces:**
- Consumes: Task 1 新增列。
- Produces: `QualityResult` 新增字段：
  - `pub measured_at: i64`
  - `pub cached: bool`
  - `pub source_generation: u64`
  - `pub attempts: u32`
  - `pub guard_scope: String`
  - `COLUMNS`、`get`、`list`、`upsert`、`upsert_many`、`upsert_many_tx` 全部读写新字段。读到遗留 NULL 时用 `COALESCE(measured_at, checked_at)`。

- [ ] **Step 1: 写失败测试**

在 `src/quality/store.rs::tests` 添加：

```rust
fn result(key: &str, generation: u64, measured_at: i64, checked_at: i64, action: &str) -> QualityResult {
    QualityResult { key: key.into(), scope: "sync".into(), action: action.into(), reason: "pass".into(),
        checked_at, measured_at, source_generation: generation, updated_at_ms: checked_at, ..Default::default() }
}

#[test]
fn upsert_orders_by_generation_measured_checked_action() {
    let store = test_store();
    store.upsert(&result("k", 2, 100, 100, "admitted")).unwrap();
    store.upsert(&result("k", 1, 999, 999, "rejected")).unwrap();
    assert_eq!(store.get("k").unwrap().unwrap().action, "admitted", "旧代次不得覆盖");

    store.upsert(&result("k", 2, 150, 150, "rejected")).unwrap();
    assert_eq!(store.get("k").unwrap().unwrap().action, "rejected", "新测量覆盖");

    store.upsert(&result("k", 2, 150, 140, "admitted")).unwrap();
    assert_eq!(store.get("k").unwrap().unwrap().action, "rejected", "旧 checked_at 不得覆盖");

    store.upsert(&result("k", 2, 150, 150, "held")).unwrap();
    assert_eq!(store.get("k").unwrap().unwrap().action, "rejected", "同时间结论类优先于 held");

    store.upsert(&result("k", 2, 150, 150, "removed")).unwrap();
    assert_eq!(store.get("k").unwrap().unwrap().action, "removed", "同时间同优先级后写覆盖");

    store.upsert(&result("k", 2, 150, 160, "held")).unwrap();
    assert_eq!(store.get("k").unwrap().unwrap().action, "held", "较新事件覆盖旧结论");

    store.upsert(&result("k", 2, 150, 160, "rejected")).unwrap();
    assert_eq!(store.get("k").unwrap().unwrap().action, "rejected", "同时间更高优先级覆盖");

    store.upsert(&result("k", 3, 10, 10, "held")).unwrap();
    assert_eq!(store.get("k").unwrap().unwrap().action, "held", "更高代次覆盖");
}

#[test]
fn upsert_writes_new_result_fields() {
    let store = test_store();
    let mut row = result("k", 3, 50, 60, "admitted");
    row.cached = true;
    row.attempts = 2;
    row.guard_scope = "all".into();
    store.upsert(&row).unwrap();
    let got = store.get("k").unwrap().unwrap();
    assert_eq!((got.measured_at, got.cached, got.source_generation, got.attempts, got.guard_scope.as_str()),
        (50, true, 3, 2, "all"));
}
```

- [ ] **Step 2: 运行测试确认失败**

Run: `cargo test store::tests::upsert_`
Expected: FAIL（字段不存在）。

- [ ] **Step 3: 实现字段与 SQL**

按 Spec §6.4 实现 SQL 顺序比较。`ON CONFLICT(key) DO UPDATE SET ...` 的 `WHERE` 用：

```sql
excluded.source_generation > quality_results.source_generation
OR (excluded.source_generation = quality_results.source_generation
    AND (excluded.measured_at > quality_results.measured_at
         OR (excluded.measured_at = quality_results.measured_at
             AND (excluded.checked_at > quality_results.checked_at
                  OR (excluded.checked_at = quality_results.checked_at
                      AND rank(excluded.action) > rank(quality_results.action))))))
```

`rank(action)` 用 SQL `CASE`：`admitted`/`kept`/`hidden`/`removed`/`rejected` = 3；`held`/`removal_paused`/`skipped` = 2；`source_removed` = 1；其余 0。

旧路径（`gate.rs`、`engine.rs`、路由）构造结果时填：`measured_at = checked_at`、`cached = false`、`attempts = 0`、`guard_scope = "source"`、`source_generation = 0`。手动频道同样填 0。Task 4 添加 `TaskStore` 后，把 `gate.rs`、`engine.rs` 对同步源的结果构造改为读取 `source_generation_for`（见 Task 4）。

- [ ] **Step 4: 运行测试与全量检查**

Run: `cargo test store::tests::upsert_ && cargo test`
Expected: PASS（既有测试同步更新）。

- [ ] **Step 5: 提交**

```bash
git add src/quality/store.rs src/quality/gate.rs src/quality/engine.rs src/http/routes src/subscription.rs
git commit -m "feat: extend quality results with generation and cache fields"
```

---

### Task 4: TaskStore——pending、账本与源状态

**Files:**
- Create: `src/quality/task_store.rs`
- Modify: `src/quality/mod.rs`、`src/subscription.rs`（给 `PlannedChannel`、`PlannedGroup` 加 `Serialize`/`Deserialize`）、`src/state.rs`（字段与 `new`）
- Modify: `src/source_cache.rs`（串行写入、`gate_phase` 与进度节流）、`src/quality/gate.rs`、`src/quality/engine.rs`（结果代次）

**Interfaces:**
- Consumes: Task 1、Task 2。
- Produces:

```rust
pub enum PendingState { AwaitingProbe, AwaitingRetry, Held }
pub enum GuardScope { Source, All }
pub enum LedgerStatus { Measured, Admitted, Kept, Rejected, Removed, Held, RemovalPaused, Skipped }
// 三者均含 as_str() 与 parse(&str) -> Option<Self>。字符串与 Spec 表一致。

#[derive(Debug, Clone, PartialEq)]
pub struct PendingRow {
    pub id: i64, pub source_id: String, pub incarnation: String, pub generation: u64,
    pub kind: PendingKind, pub existing_gid: String, pub existing_cid: String,
    pub existing_key: String, pub existing_url_hash: String, pub planned_key: String,
    pub candidate_fingerprint: String, pub payload_version: u32, pub payload: String,
    pub plan_hash: String, pub state: PendingState, pub attempts: u32,
    pub guard_scope: GuardScope, pub next_due: i64, pub updated_at: i64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct NewPending { /* 同 PendingRow 去掉 id 与 updated_at */ }

#[derive(Debug, Clone, PartialEq)]
pub struct SourceState {
    pub source_id: String, pub incarnation: String, pub generation: u64,
    pub plan_hash: String, pub resync_due: i64, pub recovery_attempts: u32,
    pub recovery_next_due: i64, pub updated_at: i64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct LedgerRow {
    pub source_id: String, pub incarnation: String, pub candidate_fingerprint: String,
    pub source_key: String, pub url_hash: String, pub rule_hash: String,
    pub probe_fingerprint: String, pub status: LedgerStatus, pub attempts: u32,
    pub checked_at: i64, pub next_check_at: i64, pub measurement: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct StoredMeasurement {
    pub reachable: bool, pub probe_error: bool, pub error: Option<String>,
    pub http_status: Option<u16>, pub delay_ms: Option<u64>, pub speed_mib: Option<f64>,
    pub width: Option<u32>, pub height: Option<u32>, pub bytes: u64,
    #[serde(default = "default_true")]
    pub complete: bool, // false: ffprobe 被跳过或预算截断（第二份计划设置；本计划默认 true）
}
fn default_true() -> bool { true }

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PendingPayload { pub channel: PlannedChannel, pub group: PlannedGroup }

pub const LEASE_SECS: i64 = 180;
pub fn retry_backoff_secs(attempts_after_increment: u32) -> u64 // backoff_secs(attempts.saturating_sub(1))

pub struct TaskStore { conn: SharedConn }
impl TaskStore {
    pub fn new(conn: SharedConn) -> Self;
    pub fn source_state(&self, source_id: &str) -> anyhow::Result<Option<SourceState>>;
    pub fn pending_for_source(&self, source_id: &str) -> anyhow::Result<Vec<PendingRow>>;
    pub fn all_pending(&self) -> anyhow::Result<Vec<PendingRow>>;
    pub fn due_pending(&self, now: i64) -> anyhow::Result<Vec<PendingRow>>;
    pub fn pending_sources(&self) -> anyhow::Result<Vec<String>>;
    pub fn pending_for_slot(&self, slot: &crate::quality::queue::SlotKey) -> anyhow::Result<Vec<PendingRow>>; // Task 7 后启用，本任务先不写
    pub fn source_generation_for(&self, source_id: &str) -> u64;
    pub fn ledger_prune_batch(&self, cutoff: i64, limit: usize) -> anyhow::Result<usize>;

    // 事务版本：调用方已持有连接与事务
    pub fn source_state_tx(tx: &Transaction<'_>, source_id: &str) -> anyhow::Result<Option<SourceState>>;
    pub fn source_states_tx(tx: &Transaction<'_>, filter: Option<&str>) -> anyhow::Result<Vec<SourceState>>;
    pub fn put_source_state_tx(tx: &Transaction<'_>, state: &SourceState) -> anyhow::Result<()>;
    pub fn delete_source_state_tx(tx: &Transaction<'_>, source_id: &str) -> anyhow::Result<()>;
    pub fn replace_source_pending_tx(tx: &Transaction<'_>, source_id: &str, rows: &[NewPending]) -> anyhow::Result<()>;
    pub fn all_pending_tx(tx: &Transaction<'_>, filter_source: Option<&str>) -> anyhow::Result<Vec<PendingRow>>;
    pub fn bump_generation_tx(tx: &Transaction<'_>, source_id: &str, plan_hash: Option<&str>, now: i64) -> anyhow::Result<u64>;
    pub fn reset_pending_for_reprobe_tx(tx: &Transaction<'_>, source_id: &str, fingerprints: &[(i64, String)], now: i64) -> anyhow::Result<()>;
    pub fn renew_lease_tx(tx: &Transaction<'_>, ids: &[i64], next_due: i64, now: i64) -> anyhow::Result<()>;
    pub fn set_pending_state_tx(tx: &Transaction<'_>, id: i64, state: PendingState, attempts: u32, guard_scope: GuardScope, next_due: i64, now: i64) -> anyhow::Result<()>;
    pub fn delete_pending_tx(tx: &Transaction<'_>, id: i64) -> anyhow::Result<()>;
    pub fn clear_source_pending_tx(tx: &Transaction<'_>, source_id: &str) -> anyhow::Result<()>;
    pub fn clear_source_ledger_tx(tx: &Transaction<'_>, source_id: &str) -> anyhow::Result<()>;
    pub fn clear_all_pending_ledger_tx(tx: &Transaction<'_>) -> anyhow::Result<()>;
    pub fn ledger_get_tx(tx: &Transaction<'_>, source_id: &str, incarnation: &str, fingerprint: &str) -> anyhow::Result<Option<LedgerRow>>;
    pub fn ledger_put_tx(tx: &Transaction<'_>, row: &LedgerRow) -> anyhow::Result<()>;
}

// src/source_cache.rs（本任务先实现，供后续任务调用）
impl SourceCache {
    pub fn set_gate_phase(&self, source_id: &str, phase: &str, now_secs: i64);
    pub fn set_gate_progress(&self, source_id: &str, done: usize, total: usize, now_secs: i64);
    pub fn clear_gate_phase(&self, source_id: &str);
}
```

`AppState` 增加 `pub task_store: TaskStore`，在 `AppState::new` 里用 `conn.clone()` 初始化。

SourceCache 规则：

- 所有状态变更在同一互斥锁内修改内存并写盘，不再克隆状态表后解锁写盘。并发更新不得丢条目。
- `set_gate_progress` 在同一 phase 下距上次落盘不足 5 秒时只更新内存；下一次调用或 phase 变化时落盘。`set_gate_phase` 变化立即落盘。`clear_gate_phase` 清除 `gate_phase` 并立即落盘。
- `update_status` 保留原签名与行为，但改为锁内更新并写盘。

- [ ] **Step 1: 写失败测试**

在 `src/quality/task_store.rs::tests` 添加。测试用 `crate::db::connect` 临时库与 `TaskStore::new`。

```rust
#[test]
fn replace_source_pending_is_atomic_replacement() {
    // 插入两条 pending -> replace 为一条 -> 只剩新行，generation/fields 正确
}

#[test]
fn due_query_uses_pending_due_index_and_source_query_uses_source_index() {
    // EXPLAIN QUERY PLAN 的 detail 包含 quality_pending_due 与 quality_pending_source
}

#[test]
fn bump_generation_updates_state_and_pending_rows() {
    // state.generation 1 -> 2；该源 pending 行 generation 同为 2；其他源不变
}

#[test]
fn ledger_key_includes_incarnation() {
    // 同 source/fingerprint、不同 incarnation 可共存
}

#[test]
fn prune_skips_pending_referenced_rows_and_respects_cutoff() {
    // cutoff 前两行：一行被 pending 引用，一行未引用；只删未引用行
}

#[test]
fn payload_roundtrip_and_version_constant() {
    // serde_json 往返相等；PENDING_PAYLOAD_VERSION == 1
}

#[test]
fn retry_backoff_starts_at_sixty_and_caps_at_one_hour() {
    assert_eq!(retry_backoff_secs(1), 60);
    assert_eq!(retry_backoff_secs(2), 120);
    assert_eq!(retry_backoff_secs(10), 3600);
}
```

`src/source_cache.rs::tests` 添加：

```rust
#[test]
fn concurrent_status_updates_do_not_lose_entries() {
    // 多线程同时 update_status 不同源 -> 落盘文件包含全部源
}

#[test]
fn gate_progress_is_throttled_and_phase_change_flushes_immediately() {
    // phase 设置后 5 秒内多次 set_gate_progress 只落盘一次；
    // set_gate_phase 变化立即落盘；clear_gate_phase 立即清除
}
```

- [ ] **Step 2: 运行测试确认失败**

Run: `cargo test task_store::tests`
Expected: FAIL（模块不存在）。

- [ ] **Step 3: 实现 TaskStore**

按 Spec §6.1–§6.3 写 SQL。关键规则：

- `replace_source_pending_tx`：先 `DELETE FROM quality_pending WHERE source_id = ?1`，再逐行 `INSERT`。
- `bump_generation_tx`：`quality_source_state.generation = generation + 1`；`UPDATE quality_pending SET generation = ? WHERE source_id = ?`；若传 `plan_hash` 同步更新；`updated_at = now`。返回新代次。
- `reset_pending_for_reprobe_tx`：逐行更新 `candidate_fingerprint`、`state = 'awaiting_retry'`、`attempts = 0`、`next_due = now`、`generation = 当前源代次`、`updated_at = now`。
- `renew_lease_tx`：`UPDATE quality_pending SET next_due = ?, updated_at = ? WHERE id IN (...) AND state = 'awaiting_probe'`。
- `ledger_prune_batch`：`DELETE FROM quality_ledger WHERE rowid IN (SELECT l.rowid FROM quality_ledger l WHERE l.checked_at < ?1 AND NOT EXISTS (SELECT 1 FROM quality_pending p WHERE p.source_id = l.source_id AND p.incarnation = l.incarnation AND p.candidate_fingerprint = l.candidate_fingerprint) LIMIT ?2)`。
- `source_generation_for`：查不到返回 0，错误返回 0 并记录 `tracing::warn`。
- 待决策略：measurement JSON 用 `StoredMeasurement`，`error` 经 `sanitize_error_text`。

给 `PlannedChannel`、`PlannedGroup` 加 `serde::Serialize, serde::Deserialize` 派生。`src/state.rs` 加字段。`gate.rs`、`engine.rs` 对同步源构造结果时，用 `state.task_store.source_generation_for(source_id)` 填 `source_generation`（手动频道填 0）。`src/source_cache.rs` 实现单一锁内更新与写盘，并实现上述 gate phase 方法。测试使用临时状态文件路径，避免污染真实缓存目录。

- [ ] **Step 4: 运行测试确认通过**

Run: `cargo test task_store::tests && cargo test`
Expected: PASS。

- [ ] **Step 5: 提交**

```bash
git add src/quality/task_store.rs src/quality/mod.rs src/subscription.rs src/state.rs src/source_cache.rs src/quality/gate.rs src/quality/engine.rs
git commit -m "feat: add quality task store for pending, ledger, and source state"
```

---

### Task 5: apply hold、替换映射与定向 apply

**Files:**
- Modify: `src/subscription.rs`（`apply`、helper、替换映射、测试）
- Modify: `src/quality/gate.rs`（如需暴露候选字段 helper）

**Interfaces:**
- Consumes: Task 2 的 `PendingKind`、`plan_hash`、`identity`；Task 4 的 `PendingPayload`。
- Produces:

```rust
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HoldIdentity { pub gid: String, pub cid: String, pub key: String }

#[derive(Debug, Clone, Default)]
pub struct HoldSet {
    pub existing: Vec<HoldIdentity>,
    pub planned_keys: HashSet<String>,
}

impl HoldSet {
    pub fn contains_existing(&self, gid: &str, cid: &str, key: &str) -> bool;
    pub fn holds_planned(&self, key: &str) -> bool;
}

pub fn apply(config: &mut Config, source: &PlaylistSource, plan: &Plan, hold: &HoldSet) -> ApplyStats;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExistingChannelRef {
    pub gid: String, pub cid: String, pub source_key: String, pub url_hash: String,
}

#[derive(Debug, Clone, Default)]
pub struct ReplacementMap {
    pub url_changes: HashMap<String, ExistingChannelRef>, // planned_key -> 旧频道
    pub protected_existing: HashSet<String>,               // 歧义时不立即移出的旧 source_key
}

pub fn match_replacements(
    config: &Config,
    source: &PlaylistSource,
    plan: &Plan,
    paired: &[Option<(&Group, &Channel)>],
) -> ReplacementMap;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AppliedTargets {
    pub applied: bool,
    pub gid: String,
    pub cid: String,
    pub new_key: String,
    pub migrations: Vec<(String, String)>, // 旧 source_key -> 新 source_key
}

pub fn apply_new_candidate(
    config: &mut Config,
    source: &PlaylistSource,
    channel: &PlannedChannel,
    group: &PlannedGroup,
) -> anyhow::Result<AppliedTargets>;

pub fn apply_url_change(
    config: &mut Config,
    source: &PlaylistSource,
    existing_key: &str,
    channel: &PlannedChannel,
    group: &PlannedGroup,
) -> anyhow::Result<AppliedTargets>;

pub fn cleanup_empty_groups(config: &mut Config, source_id: &str, target: &str);
```

- [ ] **Step 1: 写失败测试**

在 `src/subscription.rs::tests` 添加：

```rust
#[test]
fn apply_hold_keeps_old_key_and_skips_duplicate_add() {
    // 既有频道 source_key=k1, URL=u1；plan 含同配对 planned key=k1 URL=u2；
    // HoldSet { existing: [gid,cid,k1], planned_keys: ["k1"] }
    // apply 后：频道 URL 仍为 u1，source_key 仍为 k1，频道数不变
}

#[test]
fn apply_hold_protects_channel_from_removal() {
    // 计划外且 sync_follow 的旧频道在 HoldSet.existing 中 -> 保留
}

#[test]
fn apply_hold_does_not_create_group_for_held_only_target() {
    // plan 只有 hold 新候选，目标组不存在 -> 不建组
}

#[test]
fn apply_hold_keeps_group_with_held_channel() {
    // 组内只有 hold 频道 -> 阶段六不删除该组
}

#[test]
fn replacement_map_matches_url_rename_tvg_and_empty_name() {
    // 三种重配均产出 url_changes；matched 的 planned_key 指向旧频道身份
}

#[test]
fn replacement_map_ambiguous_keeps_old_channel() {
    // 两个旧频道都可匹配一个候选 -> url_changes 为空，protected_existing 含两个旧键
}

#[test]
fn targeted_url_change_updates_url_group_and_migrates_key() {
    // apply_url_change(old_key, new payload) -> URL/字段更新，必要时换组/建组，旧键迁移，
    // 空组清理，AppliedTargets.migrations 含 (old_key, new_key)
}

#[test]
fn targeted_new_candidate_adds_and_backfills_ids() {
    // apply_new_candidate -> 频道存在、gid/cid 非空、key == planned.key
}

#[test]
fn rejected_new_candidate_reclaims_only_its_empty_group() {
    // 组只因被拒新候选而建 -> cleanup_empty_groups 删除；有其他频道的组不动
}
```

- [ ] **Step 2: 运行测试确认失败**

Run: `cargo test apply_hold && cargo test replacement_map && cargo test targeted_`
Expected: FAIL。

- [ ] **Step 3: 实现 hold 语义与 helper**

按 Spec §7.2 的阶段表修改 `apply`：

- 签名增加 `hold: &HoldSet`，既有调用点先传 `&HoldSet::default()`。
- 阶段一：只为立即候选与已存在 hold 频道建组。目标组只含 hold 候选时不创建。
- 阶段二：配对后把 `planned.key` 记入已消费集合。hold 的旧频道不更新字段、不替换 `source_key`。
- 阶段三：hold 现有身份不加入 `remove_keys`。
- 阶段四：hold 频道跳过移动。
- 阶段五：跳过 `hold.planned_keys` 与已消费计划键。
- 阶段六：含 hold 频道或 pending 保留目标的组不删除。`pending` 标记通过 `hold.planned_keys` 与目标 `target` 传入；只需保证 hold 目标组不删。

把关键阶段拆成可复用 helper：分组解析/创建、频道字段写入、键迁移、移动、空组清理。全量 `apply` 与定向 helper 共用这些函数。

实现 `match_replacements`：对 `plan` 中 `paired` 为 `None` 且判定为需要延迟的新候选，与当前配置中同源、`sync_follow=true`、不在本次计划配对集合内的旧频道，按 `rule_key`、名称、`tvg-id`、稳定基键、源内位置匹配。唯一匹配写入 `url_changes`。多对一或一对多时，把相关旧 `source_key` 放入 `protected_existing`，不写入 `url_changes`。

实现 `apply_new_candidate`、`apply_url_change`、`cleanup_empty_groups`。URL 变化通过时换组、建组、改名、键迁移、空组清理、`gid/cid` 回填。

- [ ] **Step 4: 运行测试确认通过**

Run: `cargo test subscription::tests`
Expected: PASS。

- [ ] **Step 5: 提交**

```bash
git add src/subscription.rs src/quality/gate.rs
git commit -m "feat: add apply hold semantics and targeted subscription apply helpers"
```

---

### Task 6: 引擎提交段持锁与跳过 pending 身份

**Files:**
- Modify: `src/quality/engine.rs`
- Modify: `src/quality/schedule.rs`（调用点签名）

**Interfaces:**
- Consumes: Task 4 的 `TaskStore`、`PendingRow`。
- Produces:
  - `engine::due_targets(config, results, pending: &TaskStore, scope, now, limit, measure_only, include_not_due, probe)`。
  - `engine::run` 不再在入口获取 `admission_lock`。只在进入配置提交事务前获取，并保持到提交结束。

- [ ] **Step 1: 写失败测试**

在 `src/quality/engine.rs::tests` 添加：

```rust
#[tokio::test]
async fn engine_does_not_hold_admission_lock_while_probing() {
    // 用 TcpListener 起 200ms 延迟响应的源；构造一个到期频道；
    // 测试先持有 state.admission_lock；
    // spawn engine::run；在 2 秒超时内观察到 state.quality 当前运行 phase == "probing"；
    // 释放锁后等待运行结束。
}

#[test]
fn due_targets_skips_materialized_channel_with_pending_url_change() {
    // 频道 source_id=s1, source_key=k1, 有 pending(UrlChange, existing_key=k1, 同 gid/cid)
    // due_targets 返回中不含该频道
}
```

- [ ] **Step 2: 运行测试确认失败**

Run: `cargo test engine_does_not_hold_admission_lock_while_probing && cargo test due_targets_skips_materialized`
Expected: FAIL（入口即锁住或缺少参数）。

- [ ] **Step 3: 修改引擎与 due_targets**

- 删除 `engine::run` 开头的 `let _admission = state.admission_lock.lock().await;`。
- 在探测完成、进入最终提交（配置写入或结果写入的最终提交段）前执行 `let _admission = state.admission_lock.lock().await;`，作用域覆盖整个提交。
- `due_targets` 增加 `pending: &TaskStore` 参数。遍历候选频道时，如果同源存在 `PendingKind::UrlChange` 且 `existing_gid/cid` 匹配频道，跳过该频道。
- 仅当 `config.quality.queue_enabled == false` 时走旧路径；本任务不改调度器行为。

- [ ] **Step 4: 运行测试确认通过**

Run: `cargo test engine::tests && cargo test`
Expected: PASS。

- [ ] **Step 5: 提交**

```bash
git add src/quality/engine.rs src/quality/schedule.rs
git commit -m "fix: hold admission lock only during quality engine commit"
```

---

### Task 7: 队列核心——槽、任务键、优先级与正文预算

**Files:**
- Create: `src/quality/queue.rs`
- Modify: `src/quality/mod.rs`

**Interfaces:**
- Consumes: `RunScope`、`RunTrigger`（`src/quality/state.rs`）、`GuardScope`（Task 4）。
- Produces:

```rust
pub const MAX_QUEUED_BODY_BYTES: usize = 16 * 1024 * 1024;
pub const AGING_AFTER_SECS: i64 = 300;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum SlotKey { Source(String), ManualChannel { gid: String, cid: String } }

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TaskKind { AdmissionSync, AdmissionRetry, Detect }

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum TaskKey {
    AdmissionSync(SlotKey),
    AdmissionRetry(SlotKey),
    Detect { slot: SlotKey, scope: String, run_id: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum TaskPriority { AdmissionRetry, Detect, AdmissionSync, Manual }

#[derive(Debug, Clone)]
pub struct CancelFlag(Arc<AtomicBool>);
impl CancelFlag {
    pub fn new() -> Self;
    pub fn cancel(&self);
    pub fn is_cancelled(&self) -> bool;
}

#[derive(Debug, Clone)]
pub struct Task {
    pub task_id: String, pub key: TaskKey, pub slot: SlotKey, pub kind: TaskKind,
    pub source_id: Option<String>, pub incarnation: String, pub generation: u64,
    pub run_id: Option<String>, pub parent_run_id: Option<String>,
    pub scope: Option<RunScope>, pub guard_scope: GuardScope,
    pub priority: TaskPriority, pub enqueued_at: i64,
    pub include_not_due: bool, pub bypass_cache: bool,
    pub body: Option<String>, pub body_lazy: bool,
    pub cancel: CancelFlag, pub yield_requested: CancelFlag,
}

impl Task {
    pub fn admission_sync(slot: SlotKey, source_id: &str, incarnation: &str, generation: u64, body: Option<String>, body_lazy: bool, now: i64) -> Self;
    pub fn admission_retry(slot: SlotKey, source_id: &str, incarnation: &str, generation: u64, now: i64) -> Self;
    pub fn detect(slot: SlotKey, scope: RunScope, run_id: &str, parent_run_id: &str, incarnation: &str, generation: u64, trigger: TaskTrigger) -> Self;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskTrigger { Periodic, Manual }

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TaskStats {
    pub real_probes: usize, pub cache_reused: usize, pub host_reused: usize,
    pub tested: usize, pub admitted: usize, pub removed: usize, pub rejected: usize,
    pub skipped: usize, pub hidden: usize, pub bytes: u64, pub duration_ms: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SampleClass { RealProbe, LedgerMeasurementReuse, LedgerVerdictReuse, CacheReuse, HostReuse, ManualChannel }

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SampleOutcome { Pass, Fail, ProbeError }

#[derive(Debug, Clone, PartialEq)]
pub struct SampleSummary {
    pub slot: SlotKey, pub source_id: String, pub incarnation: String, pub generation: u64,
    pub pending_id: Option<i64>, pub candidate_fingerprint: Option<String>,
    pub gid: String, pub cid: String, pub source_key: String, pub identity_key: String,
    pub guard_scope: GuardScope, pub outcome: SampleOutcome, pub class: SampleClass,
    pub measured_at: i64, pub attempts: u32, pub probe_group: String,
    pub measurement: Option<StoredMeasurement>,
    pub invalid: bool, pub note: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskDisposition { Done, Superseded, Yielded, Failed }

#[derive(Debug, Clone)]
pub struct TaskReport {
    pub task_id: String, pub generation: u64, pub disposition: TaskDisposition,
    pub stats: TaskStats, pub samples: Vec<SampleSummary>, pub note: Option<String>,
}

#[derive(Debug, Clone)]
pub struct DispatchedTask { pub task: Task }

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EnqueueOutcome {
    Queued, ReplacedQueued { dropped_task_id: String },
    SupersededRunning { cancelled_task_id: String }, NotEnqueued,
}

#[derive(Debug, Clone)]
pub struct FinishOutcome {
    pub applied: bool,
    pub slot: SlotKey,
    pub parent_ready: Option<String>, // Task 8 填充：父运行全部子任务终态
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct QueueSnapshot {
    pub queued: usize, pub running: usize, pub body_bytes: usize,
    pub slots: Vec<SlotSnapshot>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlotSnapshot {
    pub slot: SlotKey, pub running_task: Option<String>, pub queued: usize,
    pub queued_kinds: Vec<TaskKind>,
}
```

`QualityQueue` 方法从本任务开始提供，Task 8 扩展：

```rust
pub struct QualityQueue { /* Mutex<QueueInner> + Notify */ }
impl QualityQueue {
    pub fn new() -> Self;
    pub fn notify(&self) -> &tokio::sync::Notify;
    pub fn enqueue(&self, task: Task, now: i64) -> EnqueueOutcome;
    pub fn try_dispatch(&self, now: i64) -> Option<DispatchedTask>;
    pub fn finish(&self, task_id: &str, generation: u64, report: TaskReport, now: i64) -> FinishOutcome;
    pub fn cancel_slot(&self, slot: &SlotKey) -> usize;
    pub fn cancel_source(&self, source_id: &str) -> usize;
    pub fn cancel_manual_channel(&self, gid: &str, cid: &str) -> usize;
    pub fn clear_all(&self) -> usize;
    pub fn slot_busy(&self, slot: &SlotKey) -> bool;
    pub fn snapshot(&self, now: i64) -> QueueSnapshot;
}
```

- [ ] **Step 1: 写失败测试**

在 `src/quality/queue.rs::tests` 添加。测试用固定 `now` 与手工构造的 `Task`：

```rust
#[test]
fn same_slot_tasks_are_serial() {
    // 同槽入队两个任务；第一次 try_dispatch 取 A；未 finish 前再 try_dispatch 返回 None；
    // finish A 后可取 B
}

#[test]
fn sync_and_retry_coexist_and_priority_orders_tasks() {
    // 同槽：入队 retry、detect、sync、另一槽 manual；
    // 派发顺序：manual -> sync -> detect -> retry（同槽受串行约束，用不同槽构造）
}

#[test]
fn admission_retry_does_not_replace_admission_sync() {
    // 同槽先 sync 再 retry：两条共存
    // 再入 sync：替换排队 sync，不动 retry
    // 再入 retry：替换排队 retry，不动 sync
}

#[test]
fn same_detect_key_replaces_queued_detect() {
    // slot+scope+run_id 相同 -> 替换；run_id 不同 -> 共存
}

#[test]
fn enqueue_same_key_supersedes_running_and_queues_new() {
    // dispatch sync A；入队 sync B；A.cancel.is_cancelled()，返回 SupersededRunning；
    // finish A 后 B 可派发
}

#[test]
fn aging_promotes_one_level_after_300s_but_not_above_manual() {
    // t=1000：retry 入队于 t=699，detect 入队于 t=1000 -> retry 先于 detect；
    // sync 入队于 t=699 与 manual 入队于 t=1000 -> manual 仍先
}

#[test]
fn body_budget_drops_oldest_and_marks_lazy() {
    // 依次入队 4 个 6 MiB 正文任务；排队正文总计 <= 16 MiB；
    // 最旧被清空且 body_lazy == true；最新仍在
}

#[test]
fn finish_cas_ignores_unknown_or_stale_task_id() {
    // dispatch A；用错误 task_id finish -> applied=false，槽仍 running；
    // 再用 A 正确 finish -> applied=true，槽空闲
}

#[test]
fn cancel_slot_marks_running_and_removes_queued() {
    // running 任务 cancel flag 置位；排队任务移除；cancel_source 覆盖该源所有槽
}
```

- [ ] **Step 2: 运行测试确认失败**

Run: `cargo test quality::queue::tests`
Expected: FAIL（模块不存在）。

- [ ] **Step 3: 实现队列核心**

实现要点：

- `QueueInner { slots: HashMap<SlotKey, Slot>, ... }`。`Slot { running: Option<Task>, queued: Vec<Task> }`。
- `try_dispatch(now)`：遍历空槽，选优先级最高的排队任务（`effective_priority = 原优先级 + 1 if now - enqueued_at >= 300 and priority < AdmissionSync`，手动不提升）。同优先级按槽轮转：维护 `last_dispatched_slot` 游标。取出后置 `slot.running`。
- `enqueue(task, now)`：
  1. 同键排队任务替换。返回 `ReplacedQueued`。
  2. 同键运行中任务置 `cancel.cancel()`，返回 `SupersededRunning`，新任务入排队。
  3. 其余追加排队。
  4. 正文预算：累加排队任务 `body` 字节；超过 `MAX_QUEUED_BODY_BYTES` 时，从最旧排队任务开始置 `body = None`、`body_lazy = true`，直到不超预算。运行中任务正文不计入。
- `finish(task_id, generation, report, now)`：仅当槽 `running.task_id == task_id` 时应用。清除 running。否则返回 `applied=false`。Task 8 在此补充父运行子任务记账。
- `clear_all`：清空所有排队任务，所有运行任务 cancel flag 置位，返回受影响任务数。
- `cancel_slot`：清空该槽排队任务；运行任务置 cancel flag；返回排队移除数。
- 所有方法内部用 `std::sync::Mutex`。调用 `notify.notify_one()` 唤醒等待者。

- [ ] **Step 4: 运行测试确认通过**

Run: `cargo test quality::queue::tests`
Expected: PASS。

- [ ] **Step 5: 提交**

```bash
git add src/quality/queue.rs src/quality/mod.rs
git commit -m "feat: add quality task queue slots, priorities, and body budget"
```

---

### Task 8: 父运行调度——串行、暂停、取消与注册表

**Files:**
- Modify: `src/quality/queue.rs`
- Modify: `src/quality/mod.rs`

**Interfaces:**
- Consumes: Task 7 的队列。
- Produces:

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParentState { Queued, Active, Paused, Done, Cancelled, Failed }

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParentKind { Manual, Periodic, SyntheticRetryAll }

#[derive(Debug, Clone)]
pub struct ChildState {
    pub task_id: Option<String>,
    pub state: ChildTaskState,
    pub samples: Vec<SampleSummary>,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChildTaskState { Pending, Running, Done, Cancelled, Failed }

#[derive(Debug, Clone)]
pub struct ParentRun {
    pub run_id: String, pub trigger: RunTrigger, pub scope: RunScope, pub kind: ParentKind,
    pub state: ParentState, pub cancel: CancelFlag,
    pub created_at: i64, pub started_at: Option<i64>, pub finished_at: Option<i64>,
    pub children: BTreeMap<SlotKey, ChildState>,
    pub stats: TaskStats,
    pub bypass_cache: bool, pub include_not_due: bool, pub measure_only: bool,
}

#[derive(Debug, Clone)]
pub struct ChildSnapshot { pub slot: SlotKey, pub state: ChildTaskState, pub task_id: Option<String> }

#[derive(Debug, Clone)]
pub struct ParentSnapshot {
    pub run_id: String, pub trigger: RunTrigger, pub scope: RunScope, pub kind: ParentKind,
    pub state: ParentState, pub children: Vec<ChildSnapshot>, pub stats: TaskStats,
    pub queued_secs: i64, pub queue_position: usize,
    pub bypass_cache: bool, pub include_not_due: bool, pub measure_only: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParentEnqueueOutcome { Queued { run_id: String }, ReplacedQueued { old_run_id: String, run_id: String } }

impl QualityQueue {
    pub fn register_parent(&self, parent: ParentRun, free_slots: Vec<SlotKey>, now: i64) -> ParentEnqueueOutcome;
    pub fn finish_parent(&self, run_id: &str, state: ParentState, stats: TaskStats, now: i64) -> bool;
    pub fn cancel_parent(&self, run_id: Option<&str>, now: i64) -> Option<Vec<String>>;
    pub fn parent_snapshot(&self, run_id: &str, now: i64) -> Option<ParentSnapshot>;
    pub fn parent_runs(&self, now: i64) -> Vec<ParentSnapshot>;
    pub fn parent_samples(&self, run_id: &str) -> Option<Vec<SampleSummary>>;
    pub fn active_parent_id(&self) -> Option<String>;
}
```

`finish` 的 `FinishOutcome.parent_ready` 规则：当任务属于父运行且全部子任务进入终态（`Done`/`Cancelled`/`Failed`）时，返回 `Some(parent_run_id)`。同一 `parent_ready` 只返回一次。

- [ ] **Step 1: 写失败测试**

在 `src/quality/queue.rs::tests` 增加：

```rust
#[test]
fn all_parent_children_dispatch_per_slot_and_ready_after_all_terminal() {
    // 注册 All 父运行，free_slots = [s1, s2]；激活后派发两个 detect 任务；
    // 完成其一 parent_ready=None；完成第二个 parent_ready=Some(run_id)；父状态仍 Active 等待提交
}

#[test]
fn manual_parent_pauses_periodic_at_child_boundary_and_resumes() {
    // periodic 父运行 Active，槽 s1/s2 各运行子任务；
    // 注册 manual 父运行 -> periodic 变 Paused，运行中子任务 yield_requested 置位，不再派发新子任务；
    // 子任务以 Yielded 结束时该子任务回到 Pending；
    // manual 子任务在空闲槽派发；manual finish_parent(Done) 后 periodic 恢复 Active 并重新派发剩余子任务
}

#[test]
fn queued_manual_same_scope_replaces_old_request() {
    // 同 RunScope 且同为 Manual 的排队父运行被替换；返回 ReplacedQueued；
    // 旧 run_id 查询得到 Cancelled；不同 scope 共存
}

#[test]
fn cancel_parent_cancels_only_children_not_admission_tasks() {
    // 同槽有 admission_sync；cancel 父运行后子任务取消/移除，admission_sync 仍在排队或运行
}

#[test]
fn cancel_queued_manual_removes_it_without_touching_periodic() {
    // 活跃 periodic + 排队 manual；cancel manual 只移除 manual
}

#[tokio::test]
async fn manual_parent_yields_running_admission_sync() {
    // 槽 s1 正在运行 admission_sync（批次边界可让出）；
    // 注册手动父运行 -> 同步任务 yield_requested 置位；
    // 同步任务以 Yielded 结束并发起 admission_retry 后，手动子任务在空槽派发
}

#[test]
fn pause_stops_new_children_but_keeps_parent_active_until_yielded() {
    // 验证暂停期间不派发新子任务，父子任务终态后仍可恢复
}
```

- [ ] **Step 2: 运行测试确认失败**

Run: `cargo test quality::queue::tests::all_parent_children && cargo test quality::queue::tests::manual_parent_pauses`
Expected: FAIL。

- [ ] **Step 3: 实现父运行调度**

规则：

- 同一时刻最多一个 `Active` 或 `Paused` 父运行。手动父运行在等待队列中优先于周期父运行。
- 父运行激活时，为每个 `free_slots` 槽创建 `Detect` 任务并调用 `enqueue`。任务键 `(slot, detect, scope_string, run_id)`。`scope_string` 用 `format!("{scope:?}")` 或稳定短名（后续 API 与键一致即可）。
- 手动父运行注册时：若现有 `Active` 周期父运行，置为 `Paused`，对其运行中子任务设置 `yield_requested.cancel()`，停止派发新子任务。手动父运行立即激活，在空槽上派发子任务；同槽周期子任务让出后再派发手动子任务。
- 子任务 `finish` 且 `report.disposition == Yielded` 且父运行处于 `Paused`：子任务状态回到 `Pending`，槽清空。其他终态记 `Done`/`Cancelled`/`Failed`，保存 `report.samples` 与 `report.stats`。仅当没有 `Pending`/`Running` 子任务时 `parent_ready = Some(run_id)`。
- `finish_parent(run_id, state, stats, now)`：设置终态与 `finished_at`。若该父运行是 `Paused` 的周期父运行之后的手动父运行，则在手动父运行终态后恢复被暂停的周期父运行（`Active`）并为 `Pending` 子任务重新入队。周期父运行在全部子任务终态后由 worker 调用本方法更新元数据（Task 15）。
- `cancel_parent(None, now)`：查找当前 `Active` 或 `Paused` 且 `kind == Manual` 的父运行。`cancel_parent(Some(id), now)`：按 id 查找。取消行为：排队中的父运行直接移除并标 `Cancelled`；活动/暂停父运行标 `Cancelled`，对其子任务置 cancel 并清排队子任务，清除未决子任务状态；不触碰 `AdmissionSync`/`AdmissionRetry` 任务。若取消的是暂停的周期父运行，同样允许按 id 取消。
- `parent_snapshot`：`queue_position` 为手动等待队列中的 1-based 名次；活动或非手动父运行填 0。`queued_secs` 为 `now - created_at`（未开始）或 `started_at - created_at`。
- 注册父运行时若槽已有同步/重试任务：父运行仍等待，`try_dispatch` 按优先级派发；不抢占 `AdmissionSync` 正在执行的批次。手动父运行激活时，队列对活动槽中 `AdmissionSync` 任务置 `yield_requested`，任务在批次边界让出；`Detect` 子任务通过父运行暂停让出。测试 `manual_parent_yields_running_admission_sync` 断言：手动任务在旧批次结束后获得槽，旧任务返回 `Yielded` 并把剩余 pending 交给重试任务。

- [ ] **Step 4: 运行测试确认通过**

Run: `cargo test quality::queue::tests`
Expected: PASS。

- [ ] **Step 5: 提交**

```bash
git add src/quality/queue.rs src/quality/mod.rs
git commit -m "feat: add quality detect parent run scheduler"
```

---

### Task 9: ProbeRuntime、worker 池与任务执行骨架

**Files:**
- Create: `src/quality/worker.rs`
- Modify: `src/quality/mod.rs`、`src/state.rs`（`quality_queue: Arc<QualityQueue>`、`probe_runtime: Arc<ProbeRuntime>`、`prober: Arc<dyn Prober>` 需 `ArcSwap` 或普通字段；使用 `ArcSwap<Arc<dyn Prober>>` 便于测试替换）

**Interfaces:**
- Consumes: Task 4 的 TaskStore、Task 7/8 的队列。
- Produces:

```rust
pub struct ProbeRuntime { /* 三个可重建信号量：probes、captures、ffprobes */ }
impl ProbeRuntime {
    pub fn new(config: &Config) -> Self;
    pub fn reconfigure(&self, config: &Config);
    pub async fn acquire_probe(&self) -> tokio::sync::OwnedSemaphorePermit;
    pub fn captures_arc(&self) -> Arc<tokio::sync::Semaphore>;
    pub fn ffprobes_arc(&self) -> Arc<tokio::sync::Semaphore>;
}

#[derive(Debug, Clone)]
pub struct TaskGroupBudget {
    pub cancel: CancelFlag, pub yield_requested: CancelFlag,
    pub started: std::time::Instant,
    pub soft_deadline: Option<std::time::Instant>, // gate_time_budget_secs > 0
    pub hard_deadline: std::time::Instant,         // min(600, gate_time_budget_secs if larger)
    pub ffprobe_count: Arc<AtomicU64>,
    pub max_ffprobe: u64,
    pub spent_bytes: Arc<AtomicU64>,
    pub max_bytes: u64, // 0 = 不限
    pub max_channels: usize, // 0 = 不限
}
impl TaskGroupBudget {
    pub fn from_config(config: &Config, cancel: CancelFlag, yield_requested: CancelFlag) -> Self;
    pub fn time_exceeded(&self) -> bool;
    pub fn soft_exceeded(&self) -> bool;
    pub fn byte_budget_exceeded(&self) -> bool;
    pub fn add_bytes(&self, bytes: u64);
}

#[derive(Debug, Clone)]
pub struct ProbeRequest {
    pub candidate: Candidate,
    pub config: Arc<Config>,
    pub resolve_upstream: bool,
    pub gates: ProbeGates,
    pub cancel: CancelFlag,
    pub yield_requested: CancelFlag,
}

#[async_trait::async_trait]
pub trait Prober: Send + Sync {
    async fn probe(&self, state: &Arc<AppState>, request: ProbeRequest) -> CandidateOutcome;
}

#[async_trait::async_trait]
pub trait TaskRunner: Send + Sync {
    async fn run(&self, dispatched: DispatchedTask) -> TaskReport;
    async fn after_finish(&self, _outcome: &FinishOutcome, _queue: &Arc<QualityQueue>) {}
}

pub struct WorkerPool;
impl WorkerPool {
    pub fn start(queue: Arc<QualityQueue>, runner: Arc<dyn TaskRunner>, workers: usize) -> Self;
    pub fn set_workers(&self, count: usize);
    pub fn current_workers(&self) -> usize;
    pub fn panics(&self) -> u64;
    pub fn stop(&self);
}

pub fn spawn_quality_workers(state: Arc<AppState>); // 读 config.quality.worker_count，启动派发器与 worker
pub async fn execute_task(state: &Arc<AppState>, dispatched: DispatchedTask) -> TaskReport; // 本任务返回 Failed("未实现") 占位，Task 11 完成
```

- [ ] **Step 1: 写失败测试**

在 `src/quality/worker.rs::tests` 添加：

```rust
#[test]
fn probe_runtime_reconfigure_applies_concurrency_and_capture_budget() {
    // concurrency=2, sample_bytes_kb=4096 => captures = 2；
    // reconfigure concurrency=1 => probes 只剩 1 许可；旧许可释放不影响新信号量
}

#[test]
fn task_group_budget_computes_hard_and_soft_deadlines() {
    // gate_time_budget_secs=0 -> soft None, hard = 600s 后
    // gate_time_budget_secs=900 -> hard = 900s 后（大于 600 用软预算）
}

#[tokio::test]
async fn worker_pool_runs_task_and_finishes_slot() {
    // 假 TaskRunner 睡眠 20ms 返回 Done；队列一个任务；
    // WorkerPool::start(queue, runner, 1)；
    // 2 秒内队列 snapshot running=0 且 runner 调用 1 次
}

#[tokio::test]
async fn worker_panic_is_isolated_and_worker_respawned() {
    // 假 runner 第一次 panic，第二次返回 Done；
    // 队列依次两个任务；最终第二个任务完成，pool.panics() == 1，current_workers() == 1
}

#[tokio::test]
async fn worker_shrink_waits_current_task_and_expands_immediately() {
    // 1 个 worker 忙时 set_workers(2) 立即变为 2；
    // 任务运行中 set_workers(1) 完成后 current_workers 降为 1
}
```

- [ ] **Step 2: 运行测试确认失败**

Run: `cargo test quality::worker::tests`
Expected: FAIL。

- [ ] **Step 3: 实现运行时、池与启动**

- `ProbeRuntime` 用 `ArcSwap<Arc<Semaphore>>` 存三个信号量。`reconfigure` 新建信号量并替换；在途许可属于旧信号量，释放时不归还新信号量。
- `WorkerPool::start` 启动一个监督任务与若干 worker 任务：
  - 派发器：等待 `queue.notify()` 或 1 秒超时；当空闲 worker 存在时调用 `queue.try_dispatch(now)`，把 `DispatchedTask` 发给一个空闲 worker（per-worker `mpsc` 通道）。
  - worker：等待任务；执行 `runner.run(dispatched)`；然后 `let outcome = queue.finish(task_id, generation, report, now)`；再 `runner.after_finish(&outcome, &queue)`；把任务结果反馈给派发器继续领取。记录当前任务 id 供 panic 清理。
  - 监督：`JoinSet` 监测 worker 退出。panic 时 `panics += 1`，调用 `queue.finish(task_id, generation, failed_report, now)` 清理槽，若 worker 数低于期望则补派 worker。缩容时把期望数调低，空闲 worker 退出，忙碌 worker 完成当前任务后退出。
- `spawn_quality_workers`：创建真实 `TaskRunner`（调用 `execute_task`），读 `worker_count` 与 `min(worker_count, concurrency.max(1))` 作为初始 worker 数；创建后台控制任务监视配置变化并调用 `set_workers`。同时定义真实 `Prober` 适配器：调用 `gate::probe_candidate`（`resolve=true`，传入任务级 `RunMemo` 与 `ProbeGates`）。
- `AppState::new` 初始化 `quality_queue: Arc::new(QualityQueue::new())`、`probe_runtime: Arc::new(ProbeRuntime::new(&config))`、`prober: ArcSwap::from_pointee(Arc::new(RealProber) as Arc<dyn Prober>)`。`AppState::replace` 调 `probe_runtime.reconfigure(&config)`。

- [ ] **Step 4: 运行测试确认通过**

Run: `cargo test quality::worker::tests && cargo test`
Expected: PASS。

- [ ] **Step 5: 提交**

```bash
git add src/quality/worker.rs src/quality/mod.rs src/state.rs
git commit -m "feat: add probe runtime and supervised worker pool"
```

---

### Task 10: 探测阶段——工作项、批次、租约、测量账本与让出

**Files:**
- Modify: `src/quality/worker.rs`
- Modify: `src/quality/task_store.rs`（补 `prepare_probe_tx` 等原语，如有需要）

**Interfaces:**
- Consumes: Task 4、Task 7–9。
- Produces:

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkItemClass { Materialized, PendingNew, PendingUrlChange, ManualChannel }

#[derive(Debug, Clone)]
pub struct WorkItem {
    pub candidate: Candidate,
    pub pending_id: Option<i64>,
    pub payload: Option<PendingPayload>,
    pub identity_key: String,
    pub candidate_fingerprint: Option<String>,
    pub class: WorkItemClass,
}

pub enum AdmissionWork { Items(Vec<WorkItem>), NeedsResync }

pub fn build_admission_work(
    config: &Config,
    source: &PlaylistSource,
    rows: &[PendingRow],
    body: Option<&str>,
    ffprobe_ready: bool,
) -> anyhow::Result<AdmissionWork>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopReason { Done, Cancelled, Yielded, SoftBudget, Truncated, TimedOut }

#[derive(Debug, Clone)]
pub struct ProbeOutcome {
    pub samples: Vec<SampleSummary>,
    pub remaining_pending_ids: Vec<i64>,
    pub stop: StopReason,
}

#[allow(clippy::too_many_arguments)]
pub async fn probe_task(
    state: &Arc<AppState>,
    task: &Task,
    items: Vec<WorkItem>,
    prober: Arc<dyn Prober>,
    runtime: Arc<ProbeRuntime>,
    budget: Arc<TaskGroupBudget>,
    now: i64,
) -> ProbeOutcome;
```

- [ ] **Step 1: 写失败测试**

在 `src/quality/worker.rs::tests` 添加：

```rust
#[tokio::test]
async fn probe_task_reaches_but_never_exceeds_global_concurrency() {
    // 4 个 pending，concurrency=2；假 Prober 记录并发并在 barrier 等待；
    // 断言最大并发 == 2，全部 4 个都有 sample，stop == Done
}

#[tokio::test]
async fn probe_task_writes_measured_ledger_and_renews_lease() {
    // 2 个 pending，每批 1 个；第一批后：账本有 status=measured 行，
    // 剩余 awaiting_probe 行 next_due 相对 measured_at 等于 now + 180（容差 2 秒）；无配置/结果改动
}

#[tokio::test]
async fn probe_task_cancel_keeps_pending_and_measurements() {
    // 第一个批次进行中置 task.cancel -> stop == Cancelled；已探测项有 measured 行；
    // pending 状态不变（仍 awaiting_probe）
}

#[tokio::test]
async fn probe_task_yield_sets_remaining_pending_retry() {
    // 第一批后置 yield_requested -> stop == Yielded；
    // 未探测 pending 变 awaiting_retry、next_due == now、attempts 不变
}

#[tokio::test]
async fn probe_task_soft_budget_and_hard_timeout_stop_probing() {
    // gate_time_budget_secs 很小 / 预算消耗触发 -> stop 为 SoftBudget / Truncated / TimedOut 之一并回填剩余 pending
}

#[tokio::test]
async fn probe_task_reuses_fresh_ledger_without_probe() {
    // 指纹匹配的 admitted 且在 interval 内 -> 不调用 Prober，sample.class == LedgerVerdictReuse
    // status=measured 且在 interval 内 -> 不调用 Prober，class == LedgerMeasurementReuse
    // 失败类 verdict 或过期 -> 调用 Prober
    // task.bypass_cache == true -> 跳过两类复用，调用 Prober
}

#[test]
fn admission_work_uses_payload_when_lazy_and_replans_with_body() {
    // body None（lazy）-> 用 pending payload 构造，URL/headers/规则与 payload 一致
    // body Some 且与 pending 一致 -> Items；body 与 pending 不匹配 -> NeedsResync
}
```

- [ ] **Step 2: 运行测试确认失败**

Run: `cargo test probe_task && cargo test admission_work_`
Expected: FAIL。

- [ ] **Step 3: 实现工作项构造与探测批次**

`build_admission_work`：

- 解析每个 pending 的 `PendingPayload`。`payload_version != PENDING_PAYLOAD_VERSION` 返回 `NeedsResync`。
- 若 `body = Some(text)`：调 `subscription::plan(config, source, &parsed_entries)`，用 `match_replacements`/配对逻辑确认每个 pending 的 `planned_key` 与现有身份仍匹配，且 `identity::plan_hash(config, source)` 等于 pending.plan_hash。不一致返回 `NeedsResync`。一致时用重新规划的 `PlannedChannel`/`PlannedGroup` 作为 payload。
- 若 `body = None`：直接用 pending 存储的 payload。
- 每个 work item 构造 `Candidate`：复用 `gate::candidate_rules`、`gate::select_targets` 的字段约定（`key = planned_key`、`source_key = planned_key`、`url = payload.channel.url`、`gid/cid/existing_key` 来自 pending、`is_url_change = kind == UrlChange`、`existing_url` 来自当前配置匹配现有频道）。显式设置 `existing_url = None` 对于新候选。
- 计算 `identity_key` 与 `candidate_fingerprint`：`rule_hash` 用 `ProbeSignature::from_config(config, ffprobe_ready)` + 有效规则；`probe_fingerprint` 用同一签名 JSON 或字段串。URL 用 `canonical_url`（去空白、保留 `$` 前原样；现有 `url_hash_hex` 忽略 `$` 后缀，但指纹用规范 URL）。headers/proxy digest 按当前配置与 payload 计算。

`probe_task` 流程（批次间的时间戳与租约使用 `crate::schedule::now_epoch()` 取当前值；测试断言相对差值与容差，不依赖固定日历时间。`now` 参数只作为初始参考）：

1. 将参与本次的 pending 行统一置 `awaiting_probe`、`next_due = now + LEASE_SECS`，在同源锁无关的短事务中完成（只拿连接锁）。
2. 遍历 work items，按批次（`batch = min(concurrency, remaining max_channels)`）并发执行：
   - 每个 item 先查账本复用（仅当 `!task.bypass_cache` 且非 ManualChannel）：
     - 指纹匹配，`status in {Admitted, Kept}`，`checked_at + interval_secs > now` → 复用通过判定，`SampleClass::LedgerVerdictReuse`，不调用 Prober。
     - 指纹匹配，`status == Measured`，`checked_at + interval_secs > now`，且 measurement 完整 → 用存储测量判定，`SampleClass::LedgerMeasurementReuse`，不调用 Prober，不计真实探测。
     - 其余 → 真实探测。
   - 真实探测：`runtime.acquire_probe().await`；用 `ProbeGates` 绑定 runtime 的 capture/ffprobe 信号量与 `budget.ffprobe_count`。`Prober::probe`。将测量封装为 `StoredMeasurement`（错误文本用 `sanitize_error_text`）。
3. 每批结束：
   - 短事务写账本测量行：`status = Measured`、`attempts = pending.attempts`、`checked_at = measured_at = now`、`next_check_at = 0`、`measurement = JSON`。缓存/账本复用项不写。
   - 短事务续租：本任务未探测的 pending 行 `next_due = 当前 epoch + LEASE_SECS`。
   - 构造 `SampleSummary`：真实探测 `probe_group = format!("{}:{}", task.task_id, batch_index)` 的稳定值（同一真实探测一行一个 group id；Plan 2 的 single-flight 会覆盖为 leader group）；账本复用按原指纹；`outcome` 由 `rules::evaluate`（或 `gate::decide` 的可复用判定函数）计算。注意：`probe_error` 映射 `SampleOutcome::ProbeError`。
   - 检查停止条件，优先级：`task.cancel` → Cancelled；`task.yield_requested` → Yielded；`budget.time_exceeded()` → TimedOut；`budget.soft_exceeded()` → SoftBudget；`budget.byte_budget_exceeded()` 或达到 max_channels → Truncated。未探测剩余项保留列表。
4. 停止条件为 Cancelled：不改剩余 pending。为 Yielded/SoftBudget/Truncated/TimedOut：短事务将剩余 pending 置 `awaiting_retry`、`next_due = now`、保留 `attempts` 与 `guard_scope`。
5. 返回 `ProbeOutcome`。

`AppState` 的 `prober` 用 `ArcSwap` 读取。`RealProber` 实现把 `ProbeRequest` 转为 `gate::probe_candidate(state, &config, &candidate, &memo, resolve_upstream, &gates)`。每个任务一个 `RunMemo`（`Arc<Mutex<RunMemo>>`），供同任务 URL 去重。

- [ ] **Step 4: 运行测试确认通过**

Run: `cargo test probe_task && cargo test admission_work_`
Expected: PASS。

- [ ] **Step 5: 提交**

```bash
git add src/quality/worker.rs src/quality/task_store.rs
git commit -m "feat: add quality probe phase with leases, ledger measurements, and yielding"
```

---

### Task 11: 判定与提交——复核、guard、转移表与定向 apply

**Files:**
- Create: `src/quality/commit.rs`
- Modify: `src/quality/worker.rs`、`src/quality/mod.rs`

**Interfaces:**
- Consumes: Task 4–10。
- Produces:

```rust
pub async fn commit_single(
    state: &Arc<AppState>, task: &Task, samples: &[SampleSummary],
    stop: StopReason, now: i64,
) -> TaskReport;

pub async fn commit_parent(state: &Arc<AppState>, run_id: &str, now: i64) -> TaskReport;

// Task 11 在 worker.rs 中将 execute_task 替换为真实实现：
pub async fn execute_task(state: &Arc<AppState>, dispatched: DispatchedTask) -> TaskReport;
```

`execute_task` 行为：

- `AdmissionSync`/`AdmissionRetry`：构造 admission work items（`admission_sync` 有 body 则重规划；`admission_retry` 只取到期 pending 用 payload）。`NeedsResync` 时写源状态 `resync_due = now` 并返回 `Failed`。调用 `probe_task` → `commit_single`。若 stop 为 Yielded/SoftBudget/Truncated/TimedOut 且有剩余 pending，调用 `queue.enqueue(AdmissionRetry…)`。
- `Detect`：工作项构造由 Task 15 提供。本任务先在 `schedule.rs` 放置签名为 `build_detect_work(state, config, scope, trigger, include_not_due, measure_only, now) -> anyhow::Result<Vec<(SlotKey, Vec<WorkItem>)>>` 的占位实现（返回 `Ok(Vec::new())`），Task 15 替换其内容。调用 `probe_task` 后只回报 `TaskReport`（不提交配置），交给父运行聚合。单子任务父运行也在父提交时提交。
- 实现 `TaskRunner::after_finish`：若 `outcome.parent_ready == Some(run_id)` 且 `disposition == Yielded` 不触发；调用 `commit_parent(state, run_id, now)`，再调用 `queue.finish_parent(run_id, Done/Failed, stats, now)`。若父运行因被暂停而有 `Pending` 子任务，不触发 `parent_ready`（队列已保证）。`commit_parent` 完成后若之前有手动父运行暂停了周期父运行，队列恢复逻辑在 `finish_parent` 内。

- [ ] **Step 1: 写失败测试**

在 `src/quality/commit.rs::tests` 添加。夹具构造临时 `AppState`、配置（源 s1、组 g1）、pending 行与账本测量行。辅助函数 `seed_measurement(pending, outcome)` 写账本 `status=measured` 与测量 JSON。

```rust
#[tokio::test]
async fn commit_new_pass_adds_channel_clears_pending_and_writes_ledger() {
    // 新候选通过 -> 配置新增频道并回填 gid/cid；
    // 结果 admitted：measured_at=测量时间、cached=false、source_generation=当前代次、
    // attempts=0、guard_scope="source"、next_check_at=measured_at+interval*3600；
    // pending 删除；账本 admitted；quality_source_state.generation 不变
}

#[tokio::test]
async fn commit_new_fail_sets_retry_backoff_and_keeps_channel_absent() {
    // 失败 -> 不新增；结果 rejected；pending awaiting_retry、attempts=1、
    // next_due=now+60；账本 rejected；结果 next_check_at=now+60；再次失败退避 120
}

#[tokio::test]
async fn commit_url_change_pass_updates_channel_key_moves_group_and_migrates_results() {
    // 旧频道旧键旧 URL；通过 -> URL/名称/分组更新；键迁移；旧键结果行迁移到新键；
    // pending 删除；账本 admitted
}

#[tokio::test]
async fn commit_url_change_fail_removes_channel_and_clears_pending() {
    // 失败 -> 频道移除；结果 removed；pending 删除；账本 removed
}

#[tokio::test]
async fn commit_url_change_probe_error_pauses_source_membership() {
    // pending url_change probe_error + 另一通过新候选：
    // 旧 URL 保留；无新增；url_change 结果 skipped、pending awaiting_retry、attempts=1；
    // 通过候选结果 held、pending awaiting_retry；均不写 verdict 配置
}

#[tokio::test]
async fn commit_new_probe_error_skips_only_that_candidate() {
    // 新候选 A probe_error、B 通过 -> B 新增；A skipped + awaiting_retry
}

#[tokio::test]
async fn commit_guard_trip_holds_without_membership_changes() {
    // 10 个候选 6 个失败触发 guard -> 无新增/移除；
    // 结果 held/removal_paused；pending held、guard_scope="source"、attempts=1、next_due=now+60；
    // 账本 held/removal_paused
}

#[tokio::test]
async fn commit_revalidation_generation_or_plan_hash_mismatch_writes_nothing() {
    // task.generation != source_state.generation 或 plan_hash 不一致：
    // 配置、结果、账本 verdict、pending 行全部不变
}

#[tokio::test]
async fn commit_revalidation_rule_change_resets_pending_and_fingerprint() {
    // 当前规则指纹与 sample 不同 -> pending awaiting_retry、attempts=0、next_due=now，
    // 更新 candidate_fingerprint；不写 verdict
}

#[tokio::test]
async fn commit_revalidation_exempt_candidate_flushes_without_probe() {
    // 候选变为免检 -> 新候选直接新增 / URL 变化直接更新；结果 admitted measured_at=now cached=false；
    // pending 删除；不写账本
}

#[tokio::test]
async fn commit_revalidation_admin_url_edit_clears_pending_and_marks_resync() {
    // 现有频道 URL hash 变化 -> 清该 pending；source_state.resync_due = now；不写 verdict
}

#[tokio::test]
async fn commit_revalidation_duplicate_source_key_is_not_added() {
    // 同 source_id 已存在同 source_key 频道 -> 不新增；pending 置 awaiting_retry 退避
}

#[tokio::test]
async fn parent_commit_drops_invalid_children_and_recomputes_guard() {
    // 两个源子样本：提交前停用源 s2 -> s2 剔除；剩余 s1 失败比例触发 guard ->
    // s1 也不改成员，写 held
}

#[tokio::test]
async fn parent_commit_applies_multiple_sources_atomically() {
    // 两个源均有效且通过 -> 两个源频道都新增，结果均写入同一事务；
    // 模拟一条 apply 失败（无效 payload）时两源均无改动
}

#[tokio::test]
async fn manual_channel_commit_hides_on_fail_keeps_on_probe_error() {
    // 手动频道 offline_on_fail=true 且超过 stale_keep_secs -> hidden 结果、质量状态 entry；
    // probe_error -> kept，不隐藏；scope=manual、source_generation=0；不写账本
}

#[tokio::test]
async fn measure_only_skips_sync_results_and_config() {
    // measure_only 任务：同步频道不写结果不改配置；手动频道写 kept 并更新状态
}
```

- [ ] **Step 2: 运行测试确认失败**

Run: `cargo test quality::commit::tests`
Expected: FAIL。

- [ ] **Step 3: 实现提交事务**

`commit_single`：

1. 获取 `admission_lock`，再 `write_lock`，再连接事务。读取最新配置（`config_store.load_tx`）。
2. 按 Spec §8.6 逐候选复核。复核读取：
   - 源状态（`incarnation`、`generation`、`plan_hash`）。
   - 配置中的源存在、`enabled`、`mode == "sync"`、`quality.enabled`（`measure_only` 除外）。
   - 免检（`quality::exempt`）、`sync_follow`。
   - 当前规则与探测指纹（用与 Task 10 相同的计算 helper）。
   - `url_change`：现有频道存在、gid/cid 一致、`source_key == existing_key`、当前 `url_hash_hex(url) == existing_url_hash`。
   - 新候选：同源当前配置无相同 `source_key`。
   - 复核失败按 Spec §8.6 表处理（清理 / awaiting_retry / resync_due / flush）。
3. 对有效样本计算 guard。`Guard { enabled, max_remove_ratio, min_remove_count, base_channels }` 取自当前配置与范围。`tested`：唯一真实样本（`SampleClass` 为 `RealProbe` 或 `LedgerMeasurementReuse`；`probe_group` 去重）；`removals`：将移除的 `url_change` 失败候选；`ManualChannel` 不计入 removals，但其真实探测计入 tested。缓存/账本判定复用样本（`LedgerVerdictReuse`、`CacheReuse`、`HostReuse`）不计入 tested/removals。
4. 按 Spec §8.5 转移表与 §8.4 规则决定每个样本的动作。
5. 在同一事务内：
   - 通过类：调 `subscription::apply_new_candidate` 或 `apply_url_change`；处理键迁移；`gid/cid` 回填。
   - 失败类：`url_change` 失败移除对应频道（复用阶段三 helper，单个键移出）；`source_removed` 不在此生成；删除后 `cleanup_empty_groups`。
   - 写结果行：按 §6.4 字段表填写 `measured_at`、`cached`、`source_generation`、`attempts`、`guard_scope`、`next_check_at`（通过：`measured_at + interval*3600`；失败/暂停/跳过：`now + retry_backoff_secs(attempts)`；`source_removed`：0）。`cached=true` 仅用于 `LedgerVerdictReuse` 及 Plan 2 的缓存/Host 复用；`LedgerMeasurementReuse` 为 false。通过时 `attempts=0`。
   - 写账本 verdict 行（`status` 对应动作；`attempts`、`checked_at=now`、`next_check_at` 与结果一致；`measurement` 来自测量行）。手动频道不写账本。`measure_only` 不写 verdict 与 ledgers verdict? Spec: `measure_only` "不写 pending/账本 verdict". 只测量时不写账本。
   - 更新/删除 pending：通过清 pending；失败/跳过/held 置状态、attempts、guard_scope、next_due。`url_change` 通过时旧键到新键的结果行迁移：删除旧键结果并写新键结果（同一事务）；键迁移来自 `subscription::AppliedTargets.migrations`。
   - `quality_source_state` 不改 generation；不更新 plan_hash。
   - 保存配置、结果、meta（如有，例如 `last_run_id` 不由 worker 写）。
6. 提交事务，调用 `state.replace(saved_config)`。
7. 生成 `TaskReport`：`stats` 从样本/动作计数；`samples` 填回写后状态；`disposition = Done`（或有误时 Failed）。

`commit_parent`：

1. 从队列取 `parent_snapshot` 与 `parent_samples`；若父运行已取消或失败返回。
2. 获取 `admission_lock`、`write_lock`、事务，读最新配置。
3. 按 §8.4 父任务顺序：
   - 校验每个子任务样本：源存在、启用、`mode=="sync"`、`incarnation` 与 `generation` 一致、质量开启、候选未免检、`sync_follow=true`、规则与探测指纹一致。失效样本剔除并按 §8.6 处理。
   - 用有效样本按父范围计算 guard（All 用全局 `base_channels`；Group 用组内物化数）。缓存/复用样本排除。
   - 事务内重新复核所有将通过/移除的候选；任一候选复核失效则从样本剔除并重算 guard。
   - 若重算后 guard 触发：不改任何配置成员；所有有效样本写 held/removal_paused 结果，pending held、attempts+1、guard_scope 设为父范围（`all` 或 `source`）；账本 held。
   - 若未触发：在同一事务内对所有源执行定向 apply、结果、账本 verdict、pending 更新、键迁移与 gid/cid 回填。
4. 提交事务并替换配置。
5. 返回 `TaskReport`（stats 汇总父运行所有子任务样本）。

`execute_task` 与 `after_finish` 按 Interfaces 实现。`measure_only` 特殊处理：成功/失败同步频道仅写测量不写结果/配置；手动频道写 `kept`/`hidden` 并更新 `state.quality` 内存条目。手动频道提交后调用 `state.quality.set_entry` 对应现有方法（参考 `engine.rs` 当前手动频道更新逻辑）。

- [ ] **Step 4: 运行测试确认通过**

Run: `cargo test quality::commit::tests && cargo test`
Expected: PASS。

- [ ] **Step 5: 提交**

```bash
git add src/quality/commit.rs src/quality/worker.rs src/quality/mod.rs
git commit -m "feat: commit queue verdicts with guard aggregation and revalidation"
```

---

### Task 12: 统一配置写入口与锁顺序

**Files:**
- Modify: `src/state.rs`
- Modify: 所有配置写调用点：`src/http/routes/{panel,groups,playlist,subs,schedule,media,logo,backup}.rs`、`src/reload.rs`、`src/epg_rules.rs`、`src/subscription.rs`、`src/quality/engine.rs`、`src/cli.rs`（如存在配置导入/重载）、`src/lib.rs` / `src/main.rs`（如调用 `reload_from_db`）

**Interfaces:**
- Consumes: Task 7–11 的队列取消接口（钩子回调可先传空实现）。
- Produces:

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConfigWriteMode { Edit, ReplaceAll }

#[derive(Debug, Default)]
pub struct MutationOutput {
    pub results: Vec<QualityResult>,
    pub delete_keys: Vec<String>,
    pub meta: Vec<(String, String)>,
}

impl AppState {
    /// 外部配置写入口。锁顺序：admission_lock -> write_lock -> 连接锁。
    /// 事务内留出钩子调用点；Task 13 接入 quality::hooks::apply_config_effects。
    /// 提交后在仍持有 admission_lock 时调用守卫回调取消任务（Task 13 接入）。
    pub async fn mutate_config_with_hook<F>(
        &self, mode: ConfigWriteMode, change: F,
    ) -> anyhow::Result<Vec<QualityResult>>
    where F: FnOnce(&mut Config) -> anyhow::Result<MutationOutput>;

    /// 调用方已持有 admission_lock。不取 admission_lock。
    pub fn mutate_config_locked<F>(
        &self, mode: ConfigWriteMode, change: F,
    ) -> anyhow::Result<Vec<QualityResult>>
    where F: FnOnce(&mut Config) -> anyhow::Result<MutationOutput>;

    // 兼容包装（全部改为 async 外部入口；内部分别提供 *_locked 版本）
    pub async fn mutate<F>(&self, change: F) -> anyhow::Result<()> where F: FnOnce(&mut Config) -> anyhow::Result<()>;
    pub async fn mutate_admission<F>(&self, meta: &[(String, String)], change: F) -> anyhow::Result<Vec<QualityResult>> ...;
    pub async fn mutate_admission_with_delete<F>(...) -> ...;
    pub async fn mutate_admission_full<F>(...) -> ...;
    pub fn mutate_admission_locked<F>(...) -> ...;
    pub fn mutate_admission_full_locked<F>(...) -> ...;
    pub async fn save_config(&self, config: Config, expected: Option<u64>) -> anyhow::Result<u64>;
    pub async fn replace_config(&self, config: Config) -> anyhow::Result<u64>;
    pub async fn reload_from_db(&self) -> anyhow::Result<bool>;
}
```

- [ ] **Step 1: 写失败测试**

在 `src/state.rs::tests` 添加：

```rust
#[tokio::test]
async fn mutate_config_with_hook_waits_for_admission_lock() {
    // 测试持有 admission_lock；spawn state.mutate(|c| {...})；100ms 后未完成；
    // 释放锁后完成且配置已保存
}

#[tokio::test]
async fn mutate_config_locked_does_not_wait_for_admission_lock() {
    // 先 let _guard = state.admission_lock.lock().await；再同步调用 mutate_config_locked；
    // 断言调用直接完成并写入配置（不尝试获取 admission_lock）
}

#[tokio::test]
async fn save_config_revision_conflict_leaves_database_unchanged() {
    // 种子 pending 与结果；以错误 expected revision 调 save_config；
    // 断言返回 StaleRevision，配置版本与 pending 均未变
}
```

路由层测试（在 `src/http/routes/quality.rs` 或最接近路由测试模块）：确认配置写路由调用后，钩子副作用已执行（Task 13 绑定矩阵后补断言）；本任务确认路由文件不再直接取 `write_lock` 或调用 `mutate_config_locked`。

- [ ] **Step 2: 运行测试确认失败**

Run: `cargo test state::tests::mutate_config_ && cargo test state::tests::save_config_revision`
Expected: FAIL。

- [ ] **Step 3: 实现统一入口与调用点迁移**

- `mutate_config_with_hook`：

```text
let _admission = self.admission_lock.lock().await;
let _write = self.write_lock.lock();
let mut conn = self.conn.lock();
let tx = conn.transaction()?;
let old = config_store.load_tx(&tx)?.unwrap_or_else(|| (*self.snapshot()).clone());
let mut next = old.clone();
let mut out = change(&mut next)?;
// 此处为本任务预留的钩子调用点；Task 13 接入 apply_config_effects。
save config (for save_config: save_if_revision with expected; else save_tx)
delete_keys; upsert results; meta
commit
self.replace(saved)
// 此处为提交后的守卫回调调用点；Task 13 接入队列取消与运行时重建。
return out.results
```

顺序说明：`old` 用于 diff 与钩子。`save_config` 版本冲突必须在写入任何副作用前检查：先读 revision 比较，或使用 `save_if_revision` 语义在 tx 内检查。若冲突返回 `StaleRevision`，事务回滚。`replace_config` 使用 `ConfigWriteMode::ReplaceAll`。

- 把 `mutate`、`mutate_admission*` 的现有函数体迁到上述 async 包装；原同步内部逻辑改名为 `mutate_admission_locked` 等供内部持有锁的调用者使用。
- 更新所有调用点为 `.await`。内部已持 `admission_lock` 的地方（`subscription::sync_locked` 提交段、`quality::engine::run` 提交段、`commit`）使用 `*_locked`。
- `ConfigWriteMode` 选择：`replace_config`（备份恢复）用 `ReplaceAll`；整份配置覆盖导入、CLI 导入与恢复用 `ReplaceAll`；编辑类路由、`mutate*`、面板保存用 `Edit`（diff 决定每源 incarnation）。
- `AppState::new` 与启动回填在无并发环境直接使用锁方法或普通写。
- `reload_from_db` 改为：取 `admission_lock`、`write_lock`，对比内存快照与库内配置，执行 `replace` 及钩子副作用（与编辑一致）；不写配置。
- `ffprobe_ready`：`mutate_config_with_hook` 在取锁前读取 `self.ffprobe_ready().await`，传给钩子（Task 13）。注意不要在持锁时 `.await` 该函数。

- [ ] **Step 4: 运行测试确认通过**

Run: `cargo test state::tests && cargo test`
Expected: PASS。

- [ ] **Step 5: 提交**

```bash
git add src/state.rs src/http/routes src/reload.rs src/epg_rules.rs src/subscription.rs src/quality/engine.rs
git commit -m "refactor: route quality config writes through unified admission-locked hook entry"
```

---

### Task 13: 配置变更联动矩阵与无探测 flush

**Files:**
- Create: `src/quality/hooks.rs`
- Modify: `src/state.rs`（接线）、`src/quality/mod.rs`、`src/quality/task_store.rs`（补 helper，如需要）

**Interfaces:**
- Consumes: Task 2、Task 4、Task 5、Task 7/8、Task 12。
- Produces:

```rust
pub struct HookContext<'a> {
    pub old: &'a Config,
    pub new: &'a mut Config,
    pub mode: ConfigWriteMode,
    pub now: i64,
    pub ffprobe_ready: bool,
}

#[derive(Debug, Default)]
pub struct HookEffects {
    pub results: Vec<QualityResult>,
    pub delete_keys: Vec<String>,
    pub cancelled_sources: Vec<String>,
    pub cancel_all: bool,
    pub cancel_manual_channels: Vec<(String, String)>,
    pub reconfigure_workers: bool,
    pub reconfigure_runtime: bool,
    pub cache_epoch_bump: bool, // Plan 2 使用
}

pub fn apply_config_effects(
    tx: &rusqlite::Transaction<'_>,
    ctx: HookContext<'_>,
) -> anyhow::Result<HookEffects>;

pub fn apply_post_commit(
    state: &AppState,
    effects: &HookEffects,
    config: &Config,
);

/// 无探测 flush 指定源的 pending。启动恢复与免检变化共用。
/// 修改 `config`，返回需要写入的结果（admitted，measured_at=now，cached=false）。
pub fn flush_pending_for_source_tx(
    tx: &rusqlite::Transaction<'_>,
    config: &mut Config,
    source_id: &str,
    now: i64,
    ffprobe_ready: bool,
) -> anyhow::Result<Vec<QualityResult>>;
```

`apply_config_effects` 在同一事务内更新 `quality_pending`、`quality_ledger`、`quality_source_state`、`quality_results`，并可直接修改 `ctx.new`（flush）。`apply_post_commit` 在提交后、仍持 `admission_lock` 时调用队列取消（`state.quality_queue.cancel_source`、`cancel_manual_channel`、`clear_all`）与运行时重建（`state.probe_runtime.reconfigure`、worker 池数量更新）。`config` 是已保存的新配置。

- [ ] **Step 1: 写失败测试**

在 `src/quality/hooks.rs::tests` 添加。每条对应 Spec §12.2 一行。辅助 `run_hook(old, new, mode, now)` 建临时库与种子行后调用 `apply_config_effects`。

```rust
#[test]
fn planning_fields_edit_deletes_pending_bumps_generation_and_resyncs() {
    // 改 source.url? 用 source.group_map/name_rules/channel url/sync_follow
    // 断言：pending 清空；source_state.generation+1、resync_due=now；账本保留；
    // effects.cancelled_sources 含该源；结果保留
}

#[test]
fn source_url_replacement_rebuilds_incarnation_and_clears_rows() {
    // 改 source.url -> 新 incarnation != 旧；generation=1；pending/ledger 删除该源；
    // cancelled_sources 含该源；resync_due=now
}

#[test]
fn source_removed_disabled_or_mode_change_clears_pending_and_ledger() {
    // 三类分别测试：删除源 -> state 删除；停用 -> state 保留、generation+1、pending/ledger 清；
    // mode 改为 aggregate 同理；取消该源任务
}

#[test]
fn rules_or_probe_edit_keeps_pending_bumps_generation_and_resets_attempts() {
    // 改 quality.rules.min_speed_mib 或 timeout_secs -> 所有受影响源 generation+1；
    // pending 保留、generation 更新、attempts=0、state=awaiting_retry、next_due=now；
    // candidate_fingerprint 变化；账本保留；cancel 相关源
}

#[test]
fn scheduling_worker_retention_edits_change_nothing() {
    // 改 interval_hours/schedule/cron/worker_count/result_retention_days ->
    // generation、pending、ledger 不变；effects 无 cancel；reconfigure 标志按字段设置
}

#[test]
fn quality_disabled_flushes_pending_without_probe() {
    // 质量 enabled true->false：pending 新候选直接加入 new 配置（gid/cid 回填）、
    // URL 变化直接更新；结果 admitted measured_at=now cached=false next_check_at=now+interval；
    // pending 清空；账本清空；不写账本；cancel_all=true
}

#[test]
fn candidate_becomes_exempt_flushes_only_affected_candidates() {
    // 源 quality_groups 中某上游组改 false -> 仅该组 pending 被 flush（新候选加入/URL 更新），
    // 其他 pending 保留；结果 admitted；受影响源账本清理；generation+1
}

#[test]
fn exemption_reverted_or_quality_reenabled_bumps_generation_without_enqueue() {
    // 免检恢复 / enabled false->true：受影响源 generation+1；账本清理；
    // 不创建 pending；不产生批量任务（effects.cancel_* 为空）
}

#[test]
fn full_replace_rebuilds_all_incarnations_and_clears_all_queue_data() {
    // mode=ReplaceAll：所有源 incarnation 新值、generation=1、plan_hash 新值；
    // 全部 pending/ledger 清空；cancel_all=true；cache_epoch_bump=true；
    // resync_due=now；cfg 中缓存重算
}

#[test]
fn manual_channel_quality_edit_has_no_hook_effect() {
    // 仅改手动频道 quality 覆盖 -> 无 pending/ledger/state 变化，无 cancel
}

#[test]
fn disabling_queue_rolls_back_by_flushing_pending_and_cancelling_all() {
    // quality.queue_enabled true->false：
    // 所有 pending 用 payload 无探测 flush（新候选加入、URL 变化更新、结果 admitted measured_at=now）；
    // pending 清理；账本保留（Spec §14.3，旧路径不读取）；cancel_all=true；cache_epoch_bump=true；reconfigure_workers=true
}
```

- [ ] **Step 2: 运行测试确认失败**

Run: `cargo test quality::hooks::tests`
Expected: FAIL。

- [ ] **Step 3: 实现分类与联动**

- 在 Task 12 预留的事务调用点接入 `apply_config_effects(&tx, HookContext { old: &old, new: &mut next, mode, now, ffprobe_ready }, &mut out)`。合并其结果（results/delete_keys）到 `MutationOutput`。保存 `next`（flush 可能修改配置）。配置保存与事务提交后，在仍持 `admission_lock` 时调用 `apply_post_commit(self, &effects, &saved)`；事务回滚或提交失败时不得调用 `apply_post_commit`。`save_config` 的版本冲突检查必须在执行 `apply_config_effects` 之前完成：先比较 `expected` 与当前 revision，冲突直接返回 `StaleRevision`，不修改任何行。

在 `hooks.rs` 实现分类 helper：

- `classify_source_change(old, new, mode, source_id)` 使用：
  - `plan_hash(old, old_source)` 与 `plan_hash(new, new_source)`。
  - source 存在性、`url`、`enabled`、`mode`。
  - 免检映射变化（`quality_groups`、`quality_channels`、group/channel `quality` 的 `enabled`、全局 `quality.enabled`）。
  - 规则/探测指纹变化：`ProbeSignature::from_config(config, ffprobe_ready)` + `quality.rules` + 各组/频道质量覆盖。全局规则/探测变化影响所有源；局部变化只影响对应源。
- 按 Spec §12.2 顺序处理 ReplaceAll、删除/停用/模式切换、URL 替换、规划变化、规则/探测变化、免检/全局关闭、免检恢复/重新开启、`queue_enabled` 切换（true→false 时按全部 pending flush 处理，并设 `cancel_all`、`cache_epoch_bump`、`reconfigure_workers`）。调度、worker、保留期字段不改状态，只设 `reconfigure_workers`/`reconfigure_runtime`。
- 所有生成的结果写入 `effects.results`（随后由 Task 12 的入口与 `MutationOutput` 合并写库）；`MutationOutput.delete_keys` 同理。
- Flush 实现：遍历受影响 pending，解析 `PendingPayload`，按 `PendingKind` 调 `subscription::apply_new_candidate` 或 `apply_url_change`（操作 `ctx.new`）；写 `admitted` 结果（`measured_at = now`、`cached = false`、`source_generation` 用新代次、`attempts = 0`、`guard_scope = "source"`、`next_check_at = now + interval`）；删除 pending；清理账本受影响源行。修改后的 `ctx.new` 由调用方保存。
- 迁移/回填：flush 产生的 `AppliedTargets` 的 `gid/cid` 用于结果 key；`cleanup_empty_groups` 仅在需要时。
- 规则/探测变化时计算每个保留 pending 的新 `candidate_fingerprint`：复用 Task 10 的指纹构造 helper（提取为公共函数 `quality::identity::pending_candidate_fingerprint(config, pending_row, payload, ffprobe_ready)` 并在本任务添加）。将结果传入 `reset_pending_for_reprobe_tx`。
- Generation 更新：`bump_generation_tx` 已同步 pending 行代次；规则/探测变化再调用 `reset_pending_for_reprobe_tx` 更新指纹与状态。避免重复自增：每个源每轮只 bump 一次。
- 新源创建：生成 `incarnation`（`uuid::Uuid::new_v4().to_string()`）、`generation = 1`、`plan_hash`、`resync_due = now`。删除源：清 pending/ledger 与 state，并加入 `cancelled_sources`。
- 免检候选判定：对 pending 新候选用 `exempt::candidate(...)`，对 URL 变化用 `exempt::channel_with_source(...)`（按新配置重新匹配现有频道）。全局关闭直接 flush 全部。
- 只修改 `quality.rs` 时注意 `HookEffects.cache_epoch_bump` 本任务只置位。

- [ ] **Step 4: 运行测试确认通过**

Run: `cargo test quality::hooks::tests && cargo test`
Expected: PASS。

- [ ] **Step 5: 提交**

```bash
git add src/quality/hooks.rs src/quality/mod.rs src/state.rs src/quality/task_store.rs
git commit -m "feat: apply config change matrix to quality pending and ledger"
```

---

### Task 14: 同步切换到队列——split、sync_commit 与 admission_sync

**Files:**
- Modify: `src/subscription.rs`
- Modify: `src/config/model.rs`（`queue_enabled` 默认改为 `true`）、`src/config.rs`（测试更新）
- Modify: `src/quality/identity.rs`（如需要公开 fingerprint helper）

**Interfaces:**
- Consumes: Task 2、4、5、7–13。
- Produces:

```rust
#[derive(Debug, Clone)]
pub struct SplitContext<'a> {
    pub config: &'a Config,
    pub source: &'a PlaylistSource,
    pub plan: &'a Plan,
    pub state: &'a SourceState,
    pub plan_hash: &'a str,
    pub ffprobe_ready: bool,
    pub now: i64,
}

#[derive(Debug, Clone)]
pub struct SplitOutcome {
    pub plan: Plan,
    pub hold: HoldSet,
    pub pending: Vec<NewPending>,
    pub pending_changed: bool,
    pub replacements: ReplacementMap,
}

pub fn split_plan(ctx: &SplitContext<'_>, paired: &[Option<(&Group, &Channel)>]) -> anyhow::Result<SplitOutcome>;
```

`sync_locked` 分支：`if config.quality.queue_enabled && config.quality.enabled` 走新路径；否则保留当前路径（质量关闭时直接全量 apply，不写 pending）。

- [ ] **Step 1: 写失败测试**

在 `src/subscription.rs::tests` 添加。测试用现有测试夹具构造本地 M3U 服务器或直接调用 `split_plan`/内部 `sync_commit` helper：

```rust
#[test]
fn split_defers_new_and_url_change_but_not_exempt_or_fixed() {
    // 质量开启：新频道 A、URL 变化 B -> pending；免检 C、sync_follow=false 的 D -> 不延迟
    // HoldSet 含 B 既有身份与 A/B 计划键；pending 字段：state=awaiting_probe、
    // next_due=now+180、attempts=0、generation=当前代次、plan_hash、payload_version=1
}

#[test]
fn split_replacement_map_turns_rename_into_url_change_and_holds_old() {
    // 旧频道 URL+改名 -> 新候选转 UrlChange，existing_key 旧键；旧频道在 hold 中
}

#[test]
fn sync_commit_generation_bumps_only_when_pending_changes() {
    // 首次同步 -> state generation 1；同内容再同步 -> 仍为 1，pending 行 generation 1；
    // 内容新增频道 -> generation 2，pending 替换
}

#[test]
fn sync_commit_immediate_apply_applies_only_non_deferred() {
    // 同步后配置含未变化频道与立即候选，不含延迟新候选 A；
    // 旧频道 B 保持旧 URL；source_removed 结果不含 hold/pending 身份
}

#[test]
fn sync_commit_replans_with_latest_config_or_returns_conflict() {
    // 事务开始前修改 source.url -> 返回冲突，配置与 pending 不变；
    // 修改非规划字段（schedule）-> 用最新配置重新规划并提交
}

#[test]
fn sync_commit_enqueues_admission_sync_with_generation_and_body() {
    // 同步后队列有 admission_sync 任务，source_id/incarnation/generation 正确；
    // 正文超过预算时为 lazy
}

#[test]
fn sync_with_no_pending_does_not_enqueue_admission_task() {
    // 全部立即 apply：无 pending 行，无 admission_sync 任务
}

#[test]
fn queue_enabled_default_is_true_and_false_uses_legacy_gate() {
    // Config::default().quality.queue_enabled == true；
    // queue_enabled=false 且质量开启 -> 走 filter_plan 旧门控，不写 pending
}
```

- [ ] **Step 2: 运行测试确认失败**

Run: `cargo test split_defers && cargo test sync_commit_ && cargo test queue_enabled_default`
Expected: FAIL。

- [ ] **Step 3: 实现 split 与同步提交**

`sync_commit` helper（同步路径内部函数）在调用方已持 `admission_lock` 的前提下自行取 `write_lock` 与连接锁并开事务。它不调用外部 hook 入口 `mutate_config_with_hook`。

`split_plan`：

1. 调 `gate::select_targets(config, source, &plan, None, 0)` 得到 `url_changed`、`new`、`kept`。`select_targets` 已跳过规则关闭、免检、`sync_follow=false`（放入 `kept`）。
2. `match_replacements(config, source, &plan, paired)`。对 `url_changes` 中的新候选从延迟集合移到 `UrlChange`，旧频道身份作为 `existing_*`；`protected_existing` 加入 `hold.existing`。
3. 为每个延时候选构造 payload 与 `NewPending`：
   - `UrlChange`：`existing_gid/cid/key` 取匹配的现有频道；`existing_url_hash = url_hash_hex(old.url)`；`identity_key = existing_key`。
   - `New`：`existing_*` 为空；`identity_key = planned.key`。
   - 计算 `candidate_fingerprint`：canonical URL（用 planned.url）、headers/proxy digest、当前有效规则 `rule_hash`、`probe_fingerprint`、`plan_hash`；`payload = serde_json::to_string(&PendingPayload { channel, group })`。
4. `hold` 加所有延迟项的 `existing` 身份与 `planned_key`。
5. `pending_changed` 由调用方在事务内与旧 pending 行比较：集合按 `(kind, existing_gid, existing_cid, existing_key, planned_key)` 排序，加指纹比较。返回 `pending` 列表与 `hold`。

`sync_commit`（在 `sync_locked` 内或提取为私有 async helper，测试通过 `#[cfg(test)]` 可见入口调用）：

1. 抓取与解析、`max_channels`/空清单拦截保持在锁外。
2. 取 `admission_lock`。用 `let ffprobe_ready = state.ffprobe_ready().await;`。
3. 开事务（`sync_commit` 取 `write_lock` 与连接锁；不得调用外部 hook 入口）。读最新配置与源。
   - 若源不存在/`mode != sync` → 返回冲突。若源 URL/规划输入与抓取时不一致 → 用最新配置对同一批 `entries` 重新 `plan` 并重算 `paired`/`split_plan`；若源已删除/URL 变化 → 返回冲突。
   - 无论是否重规划，都用最新配置、最新源与最新频道数在同一事务内重检 `max_channels` 与空清单守卫。违反时与锁外守卫返回相同的冲突或拦截结果，且事务不写入任何内容（配置、pending、队列、源状态均不变）。
4. 确保 `quality_source_state` 存在：不存在则以 `uuid` 新 incarnation、`generation = 1`、`plan_hash`、`resync_due = 0` 插入。
5. 计算当前 `plan_hash`。对比新 pending 列表与旧行集合（若 `pending_changed || state.plan_hash != plan_hash` → 新代次 `state.generation + 1`，并把所有 `NewPending.generation` 设为新代次；否则保持旧代次）。一次同步最多自增一次。
6. 在最新配置上调用 `subscription::apply(config, source, &outcome.plan, &outcome.hold)`；记录 `ApplyStats.migrations`；为立即频道回填 `gid/cid` 并生成 `source_removed` 结果（排除 hold 频道与 pending 保护键，排除规则同 §7.2）。
7. 写事务内数据：配置保存（`config_store.save_tx`，保留 revision 语义）；结果 upsert / 删除；`replace_source_pending_tx`（删除旧行并插入全部新 pending；为空则只删）；`put_source_state_tx`（新代次、plan_hash、resync_due=0、recovery 字段清零）；其他 meta 沿用现有同步逻辑（`quality_meta` 等）。
8. 提交事务，`state.replace(saved_config)`。仍持 `admission_lock` 时：
   - 若有 pending：取 fetch 到的原始正文 `body`，调 `state.quality_queue.enqueue(Task::admission_sync(SlotKey::Source(id), id, incarnation, generation, body, false, now), now)`。正文超过预算由队列置 lazy（`enqueue` 返回后若任务 body 被清空，后续无影响）。同时取消同槽旧 admission_sync（`enqueue` 处理）。
   - 无 pending：`state.quality_queue.cancel_source(id)` 清旧任务；`state.sources.set_gate_phase(id, "done", now)` 或清除（Task 4 的 SourceCache 方法）。
   - 有 pending：`state.sources.set_gate_phase(id, "queued", now)`。
9. 释放 `admission_lock`。同步状态写入（`last_try` 等）沿用现有逻辑，但要避免覆盖 `queued`/`gating`（Task 16 处理）。

质量关闭或 `queue_enabled=false`：走既有 `filter_plan` 路径不变。`queue_enabled` 默认改为 `true`，更新 Task 1 的默认值测试。

- [ ] **Step 4: 运行测试确认通过**

Run: `cargo test subscription::tests && cargo test`
Expected: PASS。

- [ ] **Step 5: 提交**

```bash
git add src/subscription.rs src/config/model.rs src/config.rs src/quality/identity.rs
git commit -m "feat: split subscription sync into immediate apply and queued admission"
```

---

### Task 15: 周期与手动检测入队

**Files:**
- Modify: `src/quality/schedule.rs`
- Modify: `src/quality/worker.rs`（`detect_items`、执行路径）
- Modify: `src/quality/queue.rs`（如需要辅助）
- Modify: `src/quality/state.rs`（如 RunScope 需要 `scope_label`）

**Interfaces:**
- Consumes: Task 7–11、Task 14。
- Produces:

```rust
pub const PENDING_SCAN_INTERVAL_SECS: u64 = 30;

pub enum ManualRunError { QueueDisabled, Disabled, InvalidScope, ScopeMissing, NoActive }

#[derive(Debug, Clone)]
pub struct ManualEnqueue {
    pub run_id: String,
    pub parent_run_id: String,
    pub queued: usize,        // 前方等待的父运行数；0 表示无更早排队
    pub position: usize,      // 手动等待队列 1-based 名次；立即活动为 0
    pub measure_only: bool,
    pub bypass_cache: bool,
}

pub fn enqueue_manual_run(
    state: &Arc<AppState>, scope: RunScope, bypass_cache: bool,
) -> Result<ManualEnqueue, ManualRunError>;

pub fn check_periodic_due(state: &Arc<AppState>, now: i64) -> bool;
pub fn enqueue_periodic_all(state: &Arc<AppState>, now: i64) -> Option<String>;
pub fn scope_exists(config: &Config, pending: &TaskStore, scope: &RunScope) -> bool;
pub fn scope_has_active(config: &Config, pending: &TaskStore, scope: &RunScope) -> bool;
pub fn build_detect_work(
    state: &Arc<AppState>, config: &Config, scope: &RunScope, trigger: TaskTrigger,
    include_not_due: bool, measure_only: bool, now: i64,
) -> anyhow::Result<Vec<(SlotKey, Vec<WorkItem>)>>;
```

- [ ] **Step 1: 写失败测试**

在 `src/quality/schedule.rs` 与 `worker.rs` 添加：

```rust
#[tokio::test]
async fn periodic_due_registers_all_parent_with_source_and_manual_children() {
    // 两个启用同步源（各有频道）+ 一个手动频道；到期 -> 父运行 All，
    // free_slots 含 Source(s1)、Source(s2)、ManualChannel(g,c)；元数据 last_run_at 未写
}

#[tokio::test]
async fn enqueue_manual_run_positions_and_defaults() {
    // 无活动父运行 -> position 0、queued 0、bypass_cache 默认由调用传 true；
    // 已有排队手动同/不同 scope -> position 与 queued 计数正确
}

#[test]
fn scope_active_checks_include_pending_only_candidates() {
    // 源分组/源频道（Plan 2）与 source scope：仅 pending 新候选 -> scope_exists 与 scope_has_active 为 true
}

#[test]
fn build_detect_work_filters_and_skips_pending_url_change_old_channels() {
    // 归档分组、空 URL、passthrough、停用源、免检、规则关闭、同身份 pending url_change 旧频道被跳过；
    // measure_only 允许规则关闭频道测量；周期只取到期，手动包含未到期；pending 行参与
}

#[tokio::test]
async fn single_source_detect_parent_commits_once_and_marks_done() {
    // Source scope 父运行一个子任务；假 Prober 通过测量；
    // 完成后结果 admitted/kept、父运行 Done、周期父运行写 last_run_at/next_run_at
}

#[tokio::test]
async fn manual_parent_commit_does_not_touch_periodic_meta() {
    // 手动运行只写 last_run_id 与摘要；last_run_at/next_run_at 不变
}

#[tokio::test]
async fn quality_disabled_manual_measure_only_skips_sync_results() {
    // quality.enabled=false 时手动请求 measure_only=true：
    // 同步频道只写测量，不写结果不改配置；手动频道写 kept 并更新 QualityState
}

#[tokio::test]
async fn materialized_removal_paused_is_retried_under_original_guard_scope() {
    // 物化频道结果 removal_paused、next_check_at 到期：
    // Source 任务产生的由 Source 检测重试（source guard）；
    // All 任务产生的由 All 父运行重试，并按全局 guard 重算
}
```

- [ ] **Step 2: 运行测试确认失败**

Run: `cargo test periodic_due_registers && cargo test enqueue_manual_run && cargo test build_detect_work`
Expected: FAIL。

- [ ] **Step 3: 实现检测入队与工作项**

- `scope_exists` / `scope_has_active`：签名增加 `pending: &TaskStore`。实现时查询 `pending.all_pending()`，对 `RunScope::Source` 检查源存在/范围内有未免检物化频道或 pending；`Group(gid)` 还需要匹配目标解析到该组的 pending（`PlannedGroup.merge_id == gid` 或用新配置 `find_target_group` 解析 `payload.group` 后得到 gid 匹配）；`Channel(gid,cid)` 匹配物化频道或 pending 现有身份（`existing_gid == gid && existing_cid == cid`）。`All` 只要有启用源或手动频道。
- `build_detect_work`：
  - 为范围内每个 `SlotKey`（同步源按源聚合；手动频道设各自槽）构造 `WorkItem` 列表（复用 Task 10 的 `WorkItem`）。
  - 物化频道：复用 `engine::due_targets` 的过滤逻辑（提取公共 helper 或调用 `due_targets` 按源范围）；排除被 pending `url_change` 保护的旧频道；周期触发按 `next_check_at <= now` 或 `rule_hash`/探测指纹变化视为到期；手动触发含全部未到期；`measure_only` 允许规则关闭的频道。
  - pending 候选：范围内匹配的 pending 行；周期按 `next_due <= now`；手动全部。用 payload 构造 WorkItem（类同 Task 10 admission work）。
  - 每个 WorkItem 计算 `candidate_fingerprint`。
  - 槽分组：`Source(id)`、`ManualChannel{gid,cid}`。若手动频道属于来源 `gid/cid`，进入手动槽。
- `enqueue_manual_run`：
  - 若 `!config.quality.queue_enabled` → 返回 `Err(ManualRunError::QueueDisabled)`，调用方回退旧 `run_now`（回滚路径）。质量关闭但队列开启时允许 `measure_only = true`。
  - 校验：`measure_only = !config.quality.enabled`；质量开启时 scope 必须 `scope_exists` 且 `scope_has_active`；返回对应 `ManualRunError`。
  - 创建 `ParentRun { run_id: uuid, trigger: Manual, scope, kind: Manual, state: Queued, ... bypass_cache, include_not_due: true, measure_only }`；用 `build_detect_work` 决定 child slots（至少一个均 active 的槽；若范围只有未到期但 active 也包含）。
  - 调 `queue.register_parent(parent, child_slots, now)`。若同范围排队手动被替换，`run_id` 为新 run；返回 position/queued 由 `queue.parent_snapshot` 读取。
- `check_periodic_due` / `enqueue_periodic_all`：
  - 读 `quality_meta` 的 `last_run_at`；用现有 `next_run_at(config, last_run, now)` 判断到期；质量关闭或 `queue_enabled=false` 时由旧 engine 调度处理，本函数不触发。
  - 创建 `ParentRun { kind: Periodic, trigger: Schedule, scope: All, include_not_due: false, bypass_cache: false }`，子槽为所有启用同步源与手动频道；`register_parent`。
  - 周期父运行终态在 `worker::after_finish` 中处理：先 `commit_parent`，再 `queue.finish_parent`；若 `kind == Periodic`，写 `last_run_at = now` 与 `next_run_at = schedule::next_run_at(config, now, now)`；若 `kind == Manual`，写 `last_run_id` 与摘要，不改周期字段；`SyntheticRetryAll` 不改周期字段。
- `worker::execute_task` 的 `Detect` 分支：根据任务所属父运行与 scope 调 `build_detect_work` 取本槽的工作项；单槽父运行或所有子任务一样只探测并返回 `TaskReport { disposition, samples, stats }`；提交由 `after_finish` 在 `parent_ready` 时触发 `commit_parent`。`measure_only` 任务从父运行继承。
- `schedule::spawn`：每轮循环读取当前配置判断路径。
  - 当 `queue_enabled`（不论 `quality.enabled`）：启动 `worker::spawn_quality_workers`（若尚未启动）。当 `quality.enabled` 为真时，每 30 秒执行 `check_periodic_due`；不调用旧 engine。Task 16 在该循环中加入 `scan_due_pending` 与每日维护调用（仅在 `quality.enabled` 时）。
  - 回滚路径（`queue_enabled=false`）或质量关闭：保留旧 `engine` 调度与 `run_now` 行为；不创建队列任务。
- 保留旧 `run_now` 供 `queue_enabled=false` 的请求路径与旧测试使用；新路由在 `QueueDisabled` 时回退它。周期元数据写入位置与路径见上。

- [ ] **Step 4: 运行测试确认通过**

Run: `cargo test periodic_due_registers && cargo test enqueue_manual_run && cargo test scope_active_checks && cargo test build_detect_work && cargo test`
Expected: PASS。

- [ ] **Step 5: 提交**

```bash
git add src/quality/schedule.rs src/quality/worker.rs src/quality/queue.rs src/quality/state.rs
git commit -m "feat: enqueue periodic and manual quality detection as parent runs"
```

---

### Task 16: 到期扫描、重启恢复、来源状态与账本治理

**Files:**
- Modify: `src/quality/schedule.rs`（`scan_due_pending`、启动恢复入口、把扫描与维护接入 `spawn` 循环）
- Modify: `src/subscription.rs`（`run_due` 把 `resync_due` 视为到期）
- Modify: `src/quality/commit.rs`（启动 flush 复用）
- Modify: `src/source_cache.rs`（如需要补启动归一辅助；串行写入与节流已在 Task 4）
- Modify: `src/state.rs`（启动回填字段初始化）
- Modify: `src/lib.rs` / `src/main.rs`（启动顺序）

**Interfaces:**
- Consumes: Task 4 的 `SourceCache` 方法、Task 4–15。
- Produces:

```rust
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StartupReport {
    pub created_states: usize,
    pub removed_pending: usize,
    pub removed_ledger: usize,
    pub unsupported_sources: usize,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScanReport {
    pub retry_sources: usize,
    pub synthetic_parent: bool,
    pub skipped_busy: usize,
}

pub fn startup_backfill(
    config: &Config, task_store: &TaskStore, now: i64, ffprobe_ready: bool,
) -> anyhow::Result<StartupReport>;

pub fn scan_due_pending(
    state: &Arc<AppState>, now: i64,
) -> anyhow::Result<ScanReport>;

pub async fn startup_recover(state: Arc<AppState>);

pub fn normalize_gate_phase_at_startup(
    config: &Config, pending: &TaskStore, cache: &SourceCache,
);
```

- [ ] **Step 1: 写失败测试**

在对应模块测试中添加：

```rust
#[test]
fn startup_backfill_creates_state_and_cleans_mismatched_rows() {
    // 现有源无 state -> 新增：incarnation 非空、generation=1、plan_hash 与 plan_hash() 一致；
    // 不存在源/错 incarnation/不支持 payload_version 的 pending 被删；
    // 不支持版本额外设置源 resync_due=now；孤儿账本行删除
}

#[test]
fn scan_enqueues_source_retry_for_due_source_scope_pending() {
    // awaiting_retry 到期 / awaiting_probe 租约过期 / held source 到期 ->
    // 入队 admission_retry；键不替换 admission_sync；槽忙时跳过
}

#[test]
fn scan_groups_all_scope_held_into_synthetic_all_parent() {
    // 两个源 guard_scope=all 的 held 行到期 -> 一个 ParentKind::SyntheticRetryAll 父运行；
    // 不写周期 last_run_at
}

#[tokio::test]
async fn scan_does_not_duplicate_work_when_sync_task_present() {
    // 槽已有 admission_sync -> 扫描跳过
}

#[tokio::test]
async fn startup_recovery_resyncs_only_pending_sources_and_respects_backoff() {
    // 源 A 有 pending -> 触发同步；源 B 无 pending -> 不抓取；
    // A 抓取失败 -> recovery_attempts+1、recovery_next_due=now+backoff、pending 保留、resync_due 保留；
    // last_try/interval 不影响恢复；成功后清除恢复标记
}

#[tokio::test]
async fn restart_reuses_fresh_ledger_without_reprobing_checked_candidates() {
    // pending + 新鲜 admitted/measured 账本 -> 重同步后 worker 不调用 Prober，直接提交
}

#[test]
fn ledger_prune_respects_retention_and_pending_references() {
    // result_retention_days=7 -> 删除 8 天前且未引用行；0 -> 不删；分批 limit 生效
}

#[tokio::test]
async fn crash_after_sync_commit_before_enqueue_recovers_via_resync() {
    // 数据库有 pending 与源状态，但内存队列为空（模拟立即提交后崩溃）：
    // 启动恢复把源加入重新同步并最终入队 admission_sync；没有 pending 的已完成源不抓取
}

#[test]
fn startup_normalizes_stale_gate_phase() {
    // 残留 gating/queued：有 pending -> queued；无 pending 且无任务 -> 清除或 done
}
```

- [ ] **Step 2: 运行测试确认失败**

Run: `cargo test startup_backfill && cargo test scan_enqueues && cargo test startup_recovery && cargo test crash_after_sync_commit`
Expected: FAIL。

- [ ] **Step 3: 实现扫描、恢复、状态与治理**

**startup_backfill**（在 `AppState::new` 后、启动队列/worker 前调用，顺序不可颠倒；`main.rs` 的启动序列在 spawn 之前）：

1. 对 `config.playlist.sources` 每个源：读 state；缺失则插入 `incarnation = uuid`、`generation = 1`、`plan_hash = identity::plan_hash`、`resync_due = 0`、recovery = 0、`updated_at = now`。
2. 检查 pending：源不存在/停用/非 sync 的删；`incarnation` 与 state 不符的删；`payload_version != PENDING_PAYLOAD_VERSION` 的删并把源 `resync_due = now`。
3. 检查账本：删除源不存在或 incarnation 不匹配的行（分批）。
4. `backfill_quality_results` 已在 Task 1 完成，不重复。
5. 返回 `StartupReport { created_states, removed_pending, removed_ledger, unsupported_sources }` 以供日志。

**scan_due_pending(state, now)**（30 秒循环调用，由 `schedule::spawn` 队列路径调用；不拿 `sync_lock`）：

1. `pending = state.task_store.due_pending(now)`。
2. 过滤掉对应槽 `queue.slot_busy(slot)` 为真的源（对 `ManualChannel` 槽同理跳过）。
3. 对 `guard_scope == Source` 的源分组：为该源入队 `Task::admission_retry(SlotKey::Source(id), ...)`，`generation` 取 `source_state.generation`，不替换 `admission_sync`（队列键规则）；若源已无 pending 跳过。
4. 对 `guard_scope == All` 的到期行：聚合成一个 `ParentRun { kind: SyntheticRetryAll, trigger: Schedule, scope: All }`，子槽仅包含有待决行的源且空闲的源；已忙的源留待下一轮。若已有合成 All 父运行在排队/活动则跳过。
5. `queue.notify()` 唤醒派发器。

**startup_recover(state)**（在 spawn 之后启动的后台恢复任务）：

1. 取有 pending 的源集合。对每个源：
   - 不存在/停用/非 sync → 清理 pending/ledger/state 恢复标记。
   - 质量关闭或全部候选免检 → 取 `admission_lock`、`write_lock`，事务内调用 `hooks::flush_pending_for_source_tx(tx, config, source_id, now, ffprobe_ready)`（传入实际 ffprobe 就绪状态），保存修改后的配置、写结果、清 pending；不探测。
   - 其他 → 设置 `resync_due = now`，加入恢复队列。
2. 恢复队列处理：对每个源调用 `subscription::sync_source(state, id)`（或等价强制同步入口）。同步前检查 `recovery_next_due`：未到则跳过等待下一轮（后台循环每 30 秒检查一次）。成功清恢复标记（`recovery_attempts=0, recovery_next_due=0, resync_due=0`）；失败 `recovery_attempts += 1`、`recovery_next_due = now + retry_backoff_secs(recovery_attempts)`，保留 pending 与 `resync_due`。
3. 正常同步调度器 `subscription::run_due` 需把 `resync_due != 0 && resync_due <= now` 视为到期，忽略 `last_try` 与 interval。同步成功清除 `resync_due`；失败按 `recovery_*` 或现有 failures 退避。无 pending 的源不进入恢复队列，不因重启抓取。

**账本与孤立 pending 治理**：在质量调度循环中每日执行一次（可用 `quality_meta` 记录上次时间）：
- `quality.result_retention_days > 0` 时，循环 `ledger_prune_batch(now - days*86400, 500)` 直到返回少于 500；`0` 时跳过。
- 删除 pending 源不存在或源停用的行；清理对应 state 恢复标记。

**接入调度循环**：修改 `schedule::spawn` 的队列分支循环，每次循环调用 `scan_due_pending`，并按日判断执行治理。旧 engine 回滚路径不调用扫描。

**SourceCache 启动归一与状态接入**（写入串行化与节流方法已在 Task 4）：

- 状态语义：
  - 同步提交后若有 pending：`set_gate_phase(id, "queued", now)`。
  - worker 开始探测：`"gating"`；guard/probe_error 暂停：`"paused"`；取消：`"cancelled"`；无 pending 且无任务：`"done"` 或清除。
  - 同步不得用 `"done"` 覆盖仍有 pending 或任务的 `queued`/`gating`。
  - 启动 `normalize_gate_phase_at_startup`：存在 pending → `"queued"`；无 pending 且原 phase 为 `gating`/`queued`/`paused` → 清除或 `"done"`。
- Task 14 同步与 Task 15 worker 已在各自步骤调用 `set_gate_phase`/`set_gate_progress`/`clear_gate_phase`。本任务补启动归一与状态覆盖保护测试。
- 可观测性日志：在队列派发、任务开始/结束、guard 触发、租约回收、恢复尝试、缓存（第二份计划）处写 `tracing` 结构化字段：队列长度、运行槽数、任务真实探测数/字节/耗时/停止原因、pending 最老 age、行数、worker panic/重建次数、SQLite 写失败。字段值只用 key 哈希，不输出 URL 与请求头。

- [ ] **Step 4: 运行测试确认通过**

Run: `cargo test startup_backfill && cargo test scan_ && cargo test startup_recovery && cargo test restart_reuses && cargo test ledger_prune && cargo test crash_after_sync_commit && cargo test startup_normalizes_gate_phase && cargo test source_cache_concurrent && cargo test source_cache_progress`
Expected: PASS。

- [ ] **Step 5: 提交**

```bash
git add src/quality/schedule.rs src/quality/commit.rs src/source_cache.rs src/state.rs src/lib.rs src/main.rs
git commit -m "feat: add pending scanner, restart recovery, and serialized source status writes"
```

---

### Task 17: 接口——手动请求、运行注册表、取消与结果字段

**Files:**
- Modify: `src/http/routes/quality.rs`
- Modify: `frontend/src/api.ts`（如响应字段类型需同步；界面改动在第二份计划）
- Modify: `src/quality/state.rs`（运行注册表查询桥接，移除单一 `RunState` 作为唯一来源，保留旧字段输出）

**Interfaces:**
- Consumes: Task 15 的 `enqueue_manual_run`、Task 8 的 parent snapshot、Task 3 的 `QualityResult` 字段。
- Produces: 路由响应字段；`QualityQueue::prune_terminal_runs(&self, now: i64)`；`GET /api/quality/status` 运行数据改由队列注册表生成。

```rust
// src/http/routes/quality.rs 请求/响应
// RunRequest 字段：scope, id, source, group, key, run_mode, bypass_cache（Plan 2 增加 source_group/source_channel 解析）
// 响应：
// { "ok": true, "run_id": "...", "queued": 0, "position": 0,
//   "parent_run_id": "...", "measure_only": false, "bypass_cache": true }
// GET 运行状态响应保留旧字段，并增加：
// state, children, queue_position, queued_secs, real_probes, cache_reused, host_reused
// cancel 请求 JSON 可选 { "run_id": "..." }
```

- [ ] **Step 1: 写失败测试**

在 `src/http/routes/quality.rs` 的测试模块（若不存在则新增 `#[cfg(test)] mod tests`，用 axum `oneshot` 或直接调用解析/转换函数）：

```rust
#[test]
fn run_request_bypass_cache_defaults_true_and_scope_fields_parse() {
    // 缺失 bypass_cache -> true；false 保留；旧 scope/id 解析不变
}

#[test]
fn run_response_includes_position_parent_and_queued() {
    // 无竞争手动请求 -> queued 0、position 0、parent_run_id == run_id；
    // 已有排队手动 -> position 与 queued 正确
}

#[test]
fn cancel_without_run_id_targets_active_manual_parent_only() {
    // 活动周期父运行 + 排队手动 -> 无 run_id 取消排队/活动手动，周期父运行保留
}

#[test]
fn cancel_with_run_id_cancels_queued_manual_and_keeps_admission_tasks() {
    // 指定排队手动 run_id -> 状态 cancelled；同槽 admission_sync 仍在
}

#[test]
fn run_status_keeps_legacy_fields_and_adds_queue_fields() {
    // 快照 JSON 含 run_id/phase/tested/... 旧字段及 state/children/queue_position/queued_secs/
    // real_probes/cache_reused/host_reused
}

#[test]
fn terminal_run_status_retained_for_one_hour_or_last_64() {
    // 终态超过保留范围返回 404；范围内可查
}

#[test]
fn results_json_expose_measured_at_cached_attempts_source_generation() {
    // 结果接口返回新字段
}
```

- [ ] **Step 2: 运行测试确认失败**

Run: `cargo test http::routes::quality::tests`
Expected: FAIL。

- [ ] **Step 3: 实现接口与注册表输出**

- `RunRequest::from_json`：
  - 保留 `scope`、`id`；新增 `bypass_cache`，缺省 `true`。`run_mode` 保持现有解析。
  - 校验：空、NUL、超长字段返回 400（错误类型沿用现有 ApiError 参数错误方式）。旧 scope 规则不变。
  - 构造 `RunScope`；返回 `bypass_cache`。
- 手动检测路由：
  - 调 `enqueue_manual_run(state, scope, bypass_cache)`；`QueueDisabled` 时回退旧 `run_now`（保持旧响应字段，`position`/`parent_run_id` 按同步/立即运行填 0 与 `run_id`）；`InvalidScope`/`ScopeMissing` → 400/404（保持现有错误映射）；`Disabled` 按现有行为返回；`NoActive` 不再出现；质量关闭时队列路径允许 `measure_only`。
  - 返回 JSON 增加 `position`、`parent_run_id`、`bypass_cache`，保留 `ok`、`run_id`、`queued`、`measure_only`。
- 运行状态查询：
  - 支持查询参数 `run_id`（若现有路由形态为 `/api/quality/run/:id` 则保留；否则沿用现有参数）。查询队列 `parent_snapshot`/`parent_runs` 与终态保留表（队列中保留最近 64 个或 1 小时，超时清理）。
  - 响应从 `ParentSnapshot` 映射：旧字段由 `stats` 与 `state` 推导（`phase` 用 `state.as_str()` 或 `probing` 等现有值；`tested`/`admitted`/`removed`/`rejected`/`skipped`/`hidden` 取 stats；`bytes` 取 stats.bytes）；新增字段：`state`（queued/active/paused/done/cancelled/failed）、`children`（slot + state + task_id 数组）、`queue_position`、`queued_secs`、`real_probes`、`cache_reused`、`host_reused`。
  - 终态保留：`QualityQueue` 维护已完成父运行表，保留最近 64 个或 1 小时（配置常量），派发循环每轮调用 `prune_terminal_runs(now)` 清理超期项；查询超期返回 404。测试覆盖边界。
  - `state.quality.run_status()` 的旧实现改读队列；旧 `QualityState::try_start_run`/`finish_run` 保留给回滚路径 engine 使用。
- 取消路由：
  - 解析可选 JSON `run_id`：带则 `queue.cancel_parent(Some(id))`；不带则 `queue.cancel_parent(None)`。返回 `{ "ok": true, "cancelled": [run_id...] }` 并保留旧响应字段。
- 结果接口：确保结果 JSON 包含 `measured_at`、`cached`、`attempts`、`source_generation`、`guard_scope`（若现有路由手写 JSON 则补字段）。
- 前端 `api.ts`：`runQuality` 返回类型补 `position`、`parent_run_id`、`bypass_cache`；`QualityRun` 类型补新字段；`cancelQuality` 支持可选 `run_id`。不改界面（第二份计划做界面）。

- [ ] **Step 4: 运行测试确认通过**

Run: `cargo test http::routes::quality::tests && cargo test`
Expected: PASS。

- [ ] **Step 5: 提交**

```bash
git add src/http/routes/quality.rs src/quality/state.rs frontend/src/api.ts
git commit -m "feat: expose queue-backed quality run APIs and cancel by run id"
```

---

## 自检清单

- 规格覆盖：§1–§9、§12–§14 的每条规则至少对应上面一个任务或测试。
- 类型一致性：`TaskReport`、`SampleSummary`、`PendingRow`、`HookEffects`、`ManualEnqueue` 的名字与字段在前后任务一致。
- 所有阈值与默认值按 Spec 精确写出。没有占位符或“待定”。
- 缓存（§11）、范围扩展（§8.7 的后两种新范围与 §13.4 前端）由第二份计划实现。

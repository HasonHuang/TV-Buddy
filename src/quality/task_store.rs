//! 质量任务队列的事务事实源：pending、账本与源状态。

use std::collections::HashMap;

use anyhow::{bail, Result};
use rusqlite::{params, Connection, OptionalExtension, Row, Transaction, TransactionBehavior};
use serde::{Deserialize, Serialize};

use crate::{
    db::SharedConn,
    quality::identity::PendingKind,
    subscription::{PlannedChannel, PlannedGroup},
};

/// pending 状态字符串。
const PENDING_STATE_AWAITING_PROBE: &str = "awaiting_probe";
const PENDING_STATE_AWAITING_RETRY: &str = "awaiting_retry";
const PENDING_STATE_HELD: &str = "held";
/// guard 范围字符串。
const GUARD_SCOPE_SOURCE: &str = "source";
const GUARD_SCOPE_ALL: &str = "all";

/// pending 等待状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PendingState {
    AwaitingProbe,
    AwaitingRetry,
    Held,
}

impl PendingState {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::AwaitingProbe => PENDING_STATE_AWAITING_PROBE,
            Self::AwaitingRetry => PENDING_STATE_AWAITING_RETRY,
            Self::Held => PENDING_STATE_HELD,
        }
    }

    /// 从存储值恢复状态。未知值返回 `None`。
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim() {
            PENDING_STATE_AWAITING_PROBE => Some(Self::AwaitingProbe),
            PENDING_STATE_AWAITING_RETRY => Some(Self::AwaitingRetry),
            PENDING_STATE_HELD => Some(Self::Held),
            _ => None,
        }
    }
}

/// 产生 held 的 guard 范围。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GuardScope {
    Source,
    All,
}

impl GuardScope {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Source => GUARD_SCOPE_SOURCE,
            Self::All => GUARD_SCOPE_ALL,
        }
    }

    /// 从存储值恢复范围。未知值返回 `None`。
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim() {
            GUARD_SCOPE_SOURCE => Some(Self::Source),
            GUARD_SCOPE_ALL => Some(Self::All),
            _ => None,
        }
    }
}

/// 账本判定状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LedgerStatus {
    Measured,
    Admitted,
    Kept,
    Rejected,
    Removed,
    Held,
    RemovalPaused,
    Skipped,
}

impl LedgerStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Measured => "measured",
            Self::Admitted => "admitted",
            Self::Kept => "kept",
            Self::Rejected => "rejected",
            Self::Removed => "removed",
            Self::Held => "held",
            Self::RemovalPaused => "removal_paused",
            Self::Skipped => "skipped",
        }
    }

    /// 从存储值恢复状态。未知值返回 `None`。
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim() {
            "measured" => Some(Self::Measured),
            "admitted" => Some(Self::Admitted),
            "kept" => Some(Self::Kept),
            "rejected" => Some(Self::Rejected),
            "removed" => Some(Self::Removed),
            "held" => Some(Self::Held),
            "removal_paused" => Some(Self::RemovalPaused),
            "skipped" => Some(Self::Skipped),
            _ => None,
        }
    }
}

/// 一条 pending 行。
#[derive(Debug, Clone, PartialEq)]
pub struct PendingRow {
    pub id: i64,
    pub source_id: String,
    pub incarnation: String,
    pub generation: u64,
    pub kind: PendingKind,
    pub existing_gid: String,
    pub existing_cid: String,
    pub existing_key: String,
    pub existing_url_hash: String,
    pub planned_key: String,
    pub candidate_fingerprint: String,
    pub payload_version: u32,
    pub payload: String,
    pub plan_hash: String,
    pub state: PendingState,
    pub attempts: u32,
    pub guard_scope: GuardScope,
    pub next_due: i64,
    pub updated_at: i64,
}

/// 新建 pending 行。与 [`PendingRow`] 相比缺 `id` 与 `updated_at`。
#[derive(Debug, Clone, PartialEq)]
pub struct NewPending {
    pub source_id: String,
    pub incarnation: String,
    pub generation: u64,
    pub kind: PendingKind,
    pub existing_gid: String,
    pub existing_cid: String,
    pub existing_key: String,
    pub existing_url_hash: String,
    pub planned_key: String,
    pub candidate_fingerprint: String,
    pub payload_version: u32,
    pub payload: String,
    pub plan_hash: String,
    pub state: PendingState,
    pub attempts: u32,
    pub guard_scope: GuardScope,
    pub next_due: i64,
}

/// 一个源的状态与恢复信息。
#[derive(Debug, Clone, PartialEq)]
pub struct SourceState {
    pub source_id: String,
    pub incarnation: String,
    pub generation: u64,
    pub plan_hash: String,
    pub resync_due: i64,
    pub recovery_attempts: u32,
    pub recovery_next_due: i64,
    pub updated_at: i64,
}

/// 一条账本行。
#[derive(Debug, Clone, PartialEq)]
pub struct LedgerRow {
    pub source_id: String,
    pub incarnation: String,
    pub candidate_fingerprint: String,
    pub source_key: String,
    pub url_hash: String,
    pub rule_hash: String,
    pub probe_fingerprint: String,
    pub status: LedgerStatus,
    pub attempts: u32,
    pub checked_at: i64,
    pub next_check_at: i64,
    pub measurement: String,
}

/// 持久测量。旧记录缺 `complete` 时按 `true`。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct StoredMeasurement {
    pub reachable: bool,
    pub probe_error: bool,
    pub error: Option<String>,
    pub http_status: Option<u16>,
    pub delay_ms: Option<u64>,
    pub speed_mib: Option<f64>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub bytes: u64,
    /// `false` 表示 ffprobe 被跳过或预算截断。默认 `true`。
    #[serde(default = "default_true")]
    pub complete: bool,
}

impl Default for StoredMeasurement {
    fn default() -> Self {
        Self {
            reachable: false,
            probe_error: false,
            error: None,
            http_status: None,
            delay_ms: None,
            speed_mib: None,
            width: None,
            height: None,
            bytes: 0,
            complete: true,
        }
    }
}

fn default_true() -> bool {
    true
}

/// pending 行保存的候选载荷。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PendingPayload {
    pub channel: PlannedChannel,
    pub group: PlannedGroup,
}

/// worker 任务租约时长（秒）。
pub const LEASE_SECS: i64 = 180;

/// 失败重试退避。入参为递增后的尝试次数。
pub fn retry_backoff_secs(attempts_after_increment: u32) -> u64 {
    crate::subscription::backoff_secs(attempts_after_increment.saturating_sub(1))
}

/// pending、账本与源状态的读写仓库。
pub struct TaskStore {
    conn: SharedConn,
}

macro_rules! pending_query {
    ($($tail:tt)*) => {
        concat!(
            "SELECT id, source_id, incarnation, generation, kind, existing_gid, existing_cid, ",
            "existing_key, existing_url_hash, planned_key, candidate_fingerprint, payload_version, ",
            "payload, plan_hash, state, attempts, guard_scope, next_due, updated_at ",
            "FROM quality_pending ",
            $($tail)*
        )
    };
}

macro_rules! ledger_query {
    ($($tail:tt)*) => {
        concat!(
            "SELECT source_id, incarnation, candidate_fingerprint, source_key, url_hash, rule_hash, ",
            "probe_fingerprint, status, attempts, checked_at, next_check_at, measurement ",
            "FROM quality_ledger ",
            $($tail)*
        )
    };
}

const DUE_PENDING_QUERY: &str = pending_query!(
    "WHERE state IN ('awaiting_probe', 'awaiting_retry', 'held') AND next_due <= ?1 ORDER BY next_due, id"
);
const PENDING_FOR_SOURCE_QUERY: &str = pending_query!("WHERE source_id = ?1 ORDER BY id");
const ALL_PENDING_QUERY: &str = pending_query!("ORDER BY id");
const PENDING_SOURCES_QUERY: &str =
    "SELECT DISTINCT source_id FROM quality_pending ORDER BY source_id";
const INSERT_PENDING_SQL: &str = concat!(
    "INSERT INTO quality_pending (",
    "source_id, incarnation, generation, kind, existing_gid, existing_cid, existing_key, ",
    "existing_url_hash, planned_key, candidate_fingerprint, payload_version, payload, plan_hash, ",
    "state, attempts, guard_scope, next_due, updated_at",
    ") VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18)"
);
const SOURCE_STATE_SELECT: &str = concat!(
    "SELECT source_id, incarnation, generation, plan_hash, resync_due, recovery_attempts, ",
    "recovery_next_due, updated_at FROM quality_source_state "
);
const SOURCE_STATES_QUERY: &str = concat!(
    "SELECT source_id, incarnation, generation, plan_hash, resync_due, recovery_attempts, ",
    "recovery_next_due, updated_at FROM quality_source_state ORDER BY source_id"
);
const SOURCE_STATES_FILTER_QUERY: &str = concat!(
    "SELECT source_id, incarnation, generation, plan_hash, resync_due, recovery_attempts, ",
    "recovery_next_due, updated_at FROM quality_source_state WHERE source_id = ?1"
);
const UPSERT_SOURCE_STATE_SQL: &str = concat!(
    "INSERT INTO quality_source_state (",
    "source_id, incarnation, generation, plan_hash, resync_due, recovery_attempts, ",
    "recovery_next_due, updated_at",
    ") VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8) ",
    "ON CONFLICT(source_id) DO UPDATE SET ",
    "incarnation = excluded.incarnation, generation = excluded.generation, ",
    "plan_hash = excluded.plan_hash, resync_due = excluded.resync_due, ",
    "recovery_attempts = excluded.recovery_attempts, ",
    "recovery_next_due = excluded.recovery_next_due, updated_at = excluded.updated_at"
);
const LEDGER_GET_QUERY: &str =
    ledger_query!("WHERE source_id = ?1 AND incarnation = ?2 AND candidate_fingerprint = ?3");
const UPSERT_LEDGER_SQL: &str = concat!(
    "INSERT INTO quality_ledger (",
    "source_id, incarnation, candidate_fingerprint, source_key, url_hash, rule_hash, ",
    "probe_fingerprint, status, attempts, checked_at, next_check_at, measurement",
    ") VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12) ",
    "ON CONFLICT(source_id, incarnation, candidate_fingerprint) DO UPDATE SET ",
    "source_key = excluded.source_key, url_hash = excluded.url_hash, ",
    "rule_hash = excluded.rule_hash, probe_fingerprint = excluded.probe_fingerprint, ",
    "status = excluded.status, attempts = excluded.attempts, checked_at = excluded.checked_at, ",
    "next_check_at = excluded.next_check_at, measurement = excluded.measurement"
);
const LEDGER_PRUNE_SQL: &str = concat!(
    "DELETE FROM quality_ledger WHERE rowid IN (",
    "SELECT l.rowid FROM quality_ledger l ",
    "WHERE l.checked_at < ?1 AND NOT EXISTS (",
    "SELECT 1 FROM quality_pending p ",
    "WHERE p.source_id = l.source_id AND p.incarnation = l.incarnation ",
    "AND p.candidate_fingerprint = l.candidate_fingerprint) LIMIT ?2)"
);

fn decode_error(column: usize, message: String) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(
        column,
        rusqlite::types::Type::Text,
        Box::new(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            message,
        )),
    )
}

fn decode_pending(row: &Row<'_>) -> rusqlite::Result<PendingRow> {
    let kind_text: String = row.get(4)?;
    let kind = PendingKind::parse(&kind_text)
        .ok_or_else(|| decode_error(4, format!("未知 pending 类型: {kind_text}")))?;
    let state_text: String = row.get(14)?;
    let state = PendingState::parse(&state_text)
        .ok_or_else(|| decode_error(14, format!("未知 pending 状态: {state_text}")))?;
    let guard_text: String = row.get(16)?;
    let guard_scope = GuardScope::parse(&guard_text)
        .ok_or_else(|| decode_error(16, format!("未知 guard 范围: {guard_text}")))?;
    Ok(PendingRow {
        id: row.get(0)?,
        source_id: row.get(1)?,
        incarnation: row.get(2)?,
        generation: u64::try_from(row.get::<_, i64>(3)?).unwrap_or(0),
        kind,
        existing_gid: row.get(5)?,
        existing_cid: row.get(6)?,
        existing_key: row.get(7)?,
        existing_url_hash: row.get(8)?,
        planned_key: row.get(9)?,
        candidate_fingerprint: row.get(10)?,
        payload_version: u32::try_from(row.get::<_, i64>(11)?).unwrap_or(0),
        payload: row.get(12)?,
        plan_hash: row.get(13)?,
        state,
        attempts: u32::try_from(row.get::<_, i64>(15)?).unwrap_or(0),
        guard_scope,
        next_due: row.get(17)?,
        updated_at: row.get(18)?,
    })
}

fn decode_source_state(row: &Row<'_>) -> rusqlite::Result<SourceState> {
    Ok(SourceState {
        source_id: row.get(0)?,
        incarnation: row.get(1)?,
        generation: u64::try_from(row.get::<_, i64>(2)?).unwrap_or(0),
        plan_hash: row.get(3)?,
        resync_due: row.get(4)?,
        recovery_attempts: u32::try_from(row.get::<_, i64>(5)?).unwrap_or(0),
        recovery_next_due: row.get(6)?,
        updated_at: row.get(7)?,
    })
}

fn decode_ledger(row: &Row<'_>) -> rusqlite::Result<LedgerRow> {
    let status_text: String = row.get(7)?;
    let status = LedgerStatus::parse(&status_text)
        .ok_or_else(|| decode_error(7, format!("未知账本状态: {status_text}")))?;
    Ok(LedgerRow {
        source_id: row.get(0)?,
        incarnation: row.get(1)?,
        candidate_fingerprint: row.get(2)?,
        source_key: row.get(3)?,
        url_hash: row.get(4)?,
        rule_hash: row.get(5)?,
        probe_fingerprint: row.get(6)?,
        status,
        attempts: u32::try_from(row.get::<_, i64>(8)?).unwrap_or(0),
        checked_at: row.get(9)?,
        next_check_at: row.get(10)?,
        measurement: row.get(11)?,
    })
}

fn source_state_conn(conn: &Connection, source_id: &str) -> Result<Option<SourceState>> {
    let query = format!("{SOURCE_STATE_SELECT}WHERE source_id = ?1");
    let state = conn
        .query_row(&query, params![source_id], decode_source_state)
        .optional()?;
    Ok(state)
}

fn source_states_conn(conn: &Connection, filter: Option<&str>) -> Result<Vec<SourceState>> {
    let mut states = Vec::new();
    if let Some(source_id) = filter {
        let mut stmt = conn.prepare(SOURCE_STATES_FILTER_QUERY)?;
        let rows = stmt.query_map(params![source_id], decode_source_state)?;
        for row in rows {
            states.push(row?);
        }
    } else {
        let mut stmt = conn.prepare(SOURCE_STATES_QUERY)?;
        let rows = stmt.query_map([], decode_source_state)?;
        for row in rows {
            states.push(row?);
        }
    }
    Ok(states)
}

fn pending_rows_query(conn: &Connection, sql: &str, now: Option<i64>) -> Result<Vec<PendingRow>> {
    let mut stmt = conn.prepare(sql)?;
    let rows = match now {
        Some(now) => stmt.query_map(params![now], decode_pending)?,
        None => stmt.query_map([], decode_pending)?,
    };
    let mut pending = Vec::new();
    for row in rows {
        pending.push(row?);
    }
    Ok(pending)
}

impl TaskStore {
    pub fn new(conn: SharedConn) -> Self {
        Self { conn }
    }

    pub fn source_state(&self, source_id: &str) -> Result<Option<SourceState>> {
        let conn = self.conn.lock().unwrap_or_else(|error| error.into_inner());
        source_state_conn(&conn, source_id)
    }

    pub fn pending_for_source(&self, source_id: &str) -> Result<Vec<PendingRow>> {
        let conn = self.conn.lock().unwrap_or_else(|error| error.into_inner());
        all_pending_conn(&conn, Some(source_id))
    }

    pub fn all_pending(&self) -> Result<Vec<PendingRow>> {
        let conn = self.conn.lock().unwrap_or_else(|error| error.into_inner());
        all_pending_conn(&conn, None)
    }

    pub fn due_pending(&self, now: i64) -> Result<Vec<PendingRow>> {
        let conn = self.conn.lock().unwrap_or_else(|error| error.into_inner());
        pending_rows_query(&conn, DUE_PENDING_QUERY, Some(now))
    }

    pub fn pending_sources(&self) -> Result<Vec<String>> {
        let conn = self.conn.lock().unwrap_or_else(|error| error.into_inner());
        let mut stmt = conn.prepare(PENDING_SOURCES_QUERY)?;
        let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
        let mut sources = Vec::new();
        for row in rows {
            sources.push(row?);
        }
        Ok(sources)
    }

    /// 查询源当前代次。不存在或出错时返回 0。
    pub fn source_generation_for(&self, source_id: &str) -> u64 {
        let conn = self.conn.lock().unwrap_or_else(|error| error.into_inner());
        let query = format!("{SOURCE_STATE_SELECT}WHERE source_id = ?1");
        match conn
            .query_row(&query, params![source_id], |row| row.get::<_, i64>(2))
            .optional()
        {
            Ok(Some(generation)) => u64::try_from(generation).unwrap_or(0),
            Ok(None) => 0,
            Err(error) => {
                tracing::warn!(source_id = %source_id, %error, "读取源代次失败");
                0
            }
        }
    }

    /// 只提升源代次到给定下限，并同步保留 pending 行代次。
    ///
    /// 源状态不存在或当前代次已经不低于下限时返回 `Ok(false)`。
    pub fn raise_source_generation(
        &self,
        source_id: &str,
        generation: u64,
        now: i64,
    ) -> Result<bool> {
        let mut conn = self.conn.lock().unwrap_or_else(|error| error.into_inner());
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let Some(mut state) = source_state_conn(&tx, source_id)? else {
            tx.commit()?;
            return Ok(false);
        };
        if state.generation >= generation {
            tx.commit()?;
            return Ok(false);
        }
        state.generation = generation;
        state.updated_at = now;
        Self::put_source_state_tx(&tx, &state)?;
        tx.execute(
            "UPDATE quality_pending SET generation = ?1 WHERE source_id = ?2",
            params![i64::try_from(generation).unwrap_or(i64::MAX), source_id],
        )?;
        tx.commit()?;
        Ok(true)
    }

    pub fn ledger_prune_batch(&self, cutoff: i64, limit: usize) -> Result<usize> {
        let conn = self.conn.lock().unwrap_or_else(|error| error.into_inner());
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        let deleted = conn.execute(LEDGER_PRUNE_SQL, params![cutoff, limit])?;
        Ok(deleted)
    }

    /// 在一个立即事务内执行操作。用于启动回填等需要跨表原子写入的维护路径。
    pub fn with_tx<T>(&self, run: impl FnOnce(&Transaction<'_>) -> Result<T>) -> Result<T> {
        let mut conn = self.conn.lock().unwrap_or_else(|error| error.into_inner());
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let value = run(&tx)?;
        tx.commit()?;
        Ok(value)
    }

    /// 设置源重新同步标记时间。源状态不存在时不报错。
    pub fn set_resync_due(&self, source_id: &str, due: i64, now: i64) -> Result<()> {
        let conn = self.conn.lock().unwrap_or_else(|error| error.into_inner());
        conn.execute(
            "UPDATE quality_source_state SET resync_due = ?1, updated_at = ?2 WHERE source_id = ?3",
            params![due, now, source_id],
        )?;
        Ok(())
    }

    /// 记录一次恢复同步失败：尝试次数加一并写入退避到期时间。
    ///
    /// 返回递增后的尝试次数。源状态不存在时返回 `Ok(0)`。
    pub fn record_recovery_failure(&self, source_id: &str, now: i64) -> Result<u32> {
        let mut conn = self.conn.lock().unwrap_or_else(|error| error.into_inner());
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let previous: Option<i64> = tx
            .query_row(
                "SELECT recovery_attempts FROM quality_source_state WHERE source_id = ?1",
                params![source_id],
                |row| row.get(0),
            )
            .optional()?;
        let Some(previous) = previous else {
            tx.commit()?;
            return Ok(0);
        };
        let attempts = u32::try_from(previous)
            .unwrap_or(u32::MAX)
            .saturating_add(1)
            .max(1);
        let next_due =
            now.saturating_add(i64::try_from(retry_backoff_secs(attempts)).unwrap_or(i64::MAX));
        tx.execute(
            "UPDATE quality_source_state SET recovery_attempts = ?1, recovery_next_due = ?2, \
             updated_at = ?3 WHERE source_id = ?4",
            params![i64::from(attempts), next_due, now, source_id],
        )?;
        tx.commit()?;
        Ok(attempts)
    }

    /// 同步成功后清除重新同步与恢复标记。
    pub fn clear_recovery(&self, source_id: &str, now: i64) -> Result<()> {
        let conn = self.conn.lock().unwrap_or_else(|error| error.into_inner());
        conn.execute(
            "UPDATE quality_source_state SET resync_due = 0, recovery_attempts = 0, \
             recovery_next_due = 0, updated_at = ?1 WHERE source_id = ?2",
            params![now, source_id],
        )?;
        Ok(())
    }

    pub fn source_state_tx(tx: &Transaction<'_>, source_id: &str) -> Result<Option<SourceState>> {
        source_state_conn(tx, source_id)
    }

    pub fn source_states_tx(
        tx: &Transaction<'_>,
        filter: Option<&str>,
    ) -> Result<Vec<SourceState>> {
        source_states_conn(tx, filter)
    }

    pub fn put_source_state_tx(tx: &Transaction<'_>, state: &SourceState) -> Result<()> {
        tx.execute(
            UPSERT_SOURCE_STATE_SQL,
            params![
                state.source_id,
                state.incarnation,
                i64::try_from(state.generation).unwrap_or(i64::MAX),
                state.plan_hash,
                state.resync_due,
                i64::from(state.recovery_attempts),
                state.recovery_next_due,
                state.updated_at,
            ],
        )?;
        Ok(())
    }

    pub fn delete_source_state_tx(tx: &Transaction<'_>, source_id: &str) -> Result<()> {
        tx.execute(
            "DELETE FROM quality_source_state WHERE source_id = ?1",
            params![source_id],
        )?;
        Ok(())
    }

    pub fn replace_source_pending_tx(
        tx: &Transaction<'_>,
        source_id: &str,
        rows: &[NewPending],
    ) -> Result<()> {
        tx.execute(
            "DELETE FROM quality_pending WHERE source_id = ?1",
            params![source_id],
        )?;
        if rows.is_empty() {
            return Ok(());
        }
        let now = crate::schedule::now_epoch();
        let mut stmt = tx.prepare(INSERT_PENDING_SQL)?;
        for row in rows {
            stmt.execute(params![
                row.source_id,
                row.incarnation,
                i64::try_from(row.generation).unwrap_or(i64::MAX),
                row.kind.as_str(),
                row.existing_gid,
                row.existing_cid,
                row.existing_key,
                row.existing_url_hash,
                row.planned_key,
                row.candidate_fingerprint,
                i64::from(row.payload_version),
                row.payload,
                row.plan_hash,
                row.state.as_str(),
                i64::from(row.attempts),
                row.guard_scope.as_str(),
                row.next_due,
                now,
            ])?;
        }
        Ok(())
    }

    pub fn all_pending_tx(
        tx: &Transaction<'_>,
        filter_source: Option<&str>,
    ) -> Result<Vec<PendingRow>> {
        all_pending_conn(tx, filter_source)
    }

    pub fn bump_generation_tx(
        tx: &Transaction<'_>,
        source_id: &str,
        plan_hash: Option<&str>,
        now: i64,
    ) -> Result<u64> {
        let updated = tx.execute(
            concat!(
                "UPDATE quality_source_state SET generation = generation + 1, ",
                "plan_hash = CASE WHEN ?2 IS NULL THEN plan_hash ELSE ?2 END, ",
                "updated_at = ?3 WHERE source_id = ?1"
            ),
            params![source_id, plan_hash, now],
        )?;
        if updated == 0 {
            bail!("源状态不存在: {source_id}");
        }
        let generation: i64 = tx.query_row(
            "SELECT generation FROM quality_source_state WHERE source_id = ?1",
            params![source_id],
            |row| row.get(0),
        )?;
        let generation = u64::try_from(generation).unwrap_or(0);
        tx.execute(
            "UPDATE quality_pending SET generation = ?1 WHERE source_id = ?2",
            params![i64::try_from(generation).unwrap_or(i64::MAX), source_id],
        )?;
        Ok(generation)
    }

    pub fn reset_pending_for_reprobe_tx(
        tx: &Transaction<'_>,
        source_id: &str,
        fingerprints: &[(i64, String)],
        now: i64,
    ) -> Result<()> {
        if fingerprints.is_empty() {
            return Ok(());
        }
        let generation: Option<i64> = tx
            .query_row(
                "SELECT generation FROM quality_source_state WHERE source_id = ?1",
                params![source_id],
                |row| row.get(0),
            )
            .optional()?;
        let Some(generation) = generation else {
            bail!("源状态不存在: {source_id}");
        };
        let mut stmt = tx.prepare(concat!(
            "UPDATE quality_pending SET candidate_fingerprint = ?1, ",
            "state = 'awaiting_retry', attempts = 0, next_due = ?2, ",
            "generation = ?3, updated_at = ?2 WHERE id = ?4 AND source_id = ?5"
        ))?;
        for (id, fingerprint) in fingerprints {
            stmt.execute(params![fingerprint, now, generation, id, source_id])?;
        }
        Ok(())
    }

    /// 释放指定源待决行的到期时间，使重跑任务立即看到这些行。
    ///
    /// 只处理探测租约与重试退避中的行，不改变状态与尝试次数。
    pub fn release_source_pending_due_tx(
        tx: &Transaction<'_>,
        source_id: &str,
        now: i64,
    ) -> Result<usize> {
        let updated = tx.execute(
            "UPDATE quality_pending SET next_due = ?1, updated_at = ?1 \
             WHERE source_id = ?2 AND state IN ('awaiting_probe', 'awaiting_retry') \
             AND next_due > ?1",
            params![now, source_id],
        )?;
        Ok(updated)
    }

    pub fn renew_lease_tx(
        tx: &Transaction<'_>,
        ids: &[i64],
        next_due: i64,
        now: i64,
    ) -> Result<()> {
        update_pending_fields_tx(tx, ids, "next_due = ?, updated_at = ?", next_due, now)
    }

    /// 将参与本次探测的 pending 行置为 `awaiting_probe` 并写入租约到期时间。
    pub fn prepare_probe_tx(
        tx: &Transaction<'_>,
        ids: &[i64],
        next_due: i64,
        now: i64,
    ) -> Result<()> {
        update_pending_state_tx(tx, ids, "awaiting_probe", next_due, now)
    }

    /// 将未探测的 pending 行置为 `awaiting_retry`。保留 attempts 与 guard_scope。
    pub fn retry_pending_tx(
        tx: &Transaction<'_>,
        ids: &[i64],
        next_due: i64,
        now: i64,
    ) -> Result<()> {
        update_pending_state_tx(tx, ids, "awaiting_retry", next_due, now)
    }

    /// 查询 pending 行的尝试次数。返回 `id -> attempts`。
    pub fn pending_attempts(&self, ids: &[i64]) -> Result<HashMap<i64, u32>> {
        if ids.is_empty() {
            return Ok(HashMap::new());
        }
        let conn = self.conn.lock().unwrap_or_else(|error| error.into_inner());
        let placeholders = vec!["?"; ids.len()].join(",");
        let sql = format!("SELECT id, attempts FROM quality_pending WHERE id IN ({placeholders})");
        let values = ids
            .iter()
            .map(|id| rusqlite::types::Value::Integer(*id))
            .collect::<Vec<_>>();
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(values), |row| {
            Ok((
                row.get::<_, i64>(0)?,
                u32::try_from(row.get::<_, i64>(1)?).unwrap_or(0),
            ))
        })?;
        let mut attempts = HashMap::new();
        for row in rows {
            let (id, value) = row?;
            attempts.insert(id, value);
        }
        Ok(attempts)
    }

    /// 查询账本行。
    pub fn ledger_get(
        &self,
        source_id: &str,
        incarnation: &str,
        candidate_fingerprint: &str,
    ) -> Result<Option<LedgerRow>> {
        let conn = self.conn.lock().unwrap_or_else(|error| error.into_inner());
        let row = conn
            .query_row(
                LEDGER_GET_QUERY,
                params![source_id, incarnation, candidate_fingerprint],
                decode_ledger,
            )
            .optional()?;
        Ok(row)
    }

    pub fn set_pending_state_tx(
        tx: &Transaction<'_>,
        id: i64,
        state: PendingState,
        attempts: u32,
        guard_scope: GuardScope,
        next_due: i64,
        now: i64,
    ) -> Result<()> {
        tx.execute(
            concat!(
                "UPDATE quality_pending SET state = ?1, attempts = ?2, guard_scope = ?3, ",
                "next_due = ?4, updated_at = ?5 WHERE id = ?6"
            ),
            params![
                state.as_str(),
                i64::from(attempts),
                guard_scope.as_str(),
                next_due,
                now,
                id,
            ],
        )?;
        Ok(())
    }

    pub fn delete_pending_tx(tx: &Transaction<'_>, id: i64) -> Result<()> {
        tx.execute("DELETE FROM quality_pending WHERE id = ?1", params![id])?;
        Ok(())
    }

    pub fn clear_source_pending_tx(tx: &Transaction<'_>, source_id: &str) -> Result<()> {
        tx.execute(
            "DELETE FROM quality_pending WHERE source_id = ?1",
            params![source_id],
        )?;
        Ok(())
    }

    pub fn clear_source_ledger_tx(tx: &Transaction<'_>, source_id: &str) -> Result<()> {
        tx.execute(
            "DELETE FROM quality_ledger WHERE source_id = ?1",
            params![source_id],
        )?;
        Ok(())
    }

    /// 清除源状态上的重新同步与恢复标记。状态不存在时静默跳过。
    pub fn clear_source_recovery_tx(tx: &Transaction<'_>, source_id: &str, now: i64) -> Result<()> {
        tx.execute(
            "UPDATE quality_source_state SET resync_due = 0, recovery_attempts = 0, \
             recovery_next_due = 0, updated_at = ?1 WHERE source_id = ?2",
            params![now, source_id],
        )?;
        Ok(())
    }

    pub fn clear_all_pending_tx(tx: &Transaction<'_>) -> Result<()> {
        tx.execute("DELETE FROM quality_pending", [])?;
        Ok(())
    }

    pub fn clear_all_pending_ledger_tx(tx: &Transaction<'_>) -> Result<()> {
        Self::clear_all_pending_tx(tx)?;
        tx.execute("DELETE FROM quality_ledger", [])?;
        Ok(())
    }

    pub fn ledger_get_tx(
        tx: &Transaction<'_>,
        source_id: &str,
        incarnation: &str,
        fingerprint: &str,
    ) -> Result<Option<LedgerRow>> {
        let row = tx
            .query_row(
                LEDGER_GET_QUERY,
                params![source_id, incarnation, fingerprint],
                decode_ledger,
            )
            .optional()?;
        Ok(row)
    }

    pub fn ledger_put_tx(tx: &Transaction<'_>, row: &LedgerRow) -> Result<()> {
        tx.execute(
            UPSERT_LEDGER_SQL,
            params![
                row.source_id,
                row.incarnation,
                row.candidate_fingerprint,
                row.source_key,
                row.url_hash,
                row.rule_hash,
                row.probe_fingerprint,
                row.status.as_str(),
                i64::from(row.attempts),
                row.checked_at,
                row.next_check_at,
                row.measurement,
            ],
        )?;
        Ok(())
    }
}

fn pending_in_clause(ids: &[i64]) -> String {
    vec!["?"; ids.len()].join(",")
}

/// 更新持有探测租约的 pending 行字段。只影响 `awaiting_probe` 行。
fn update_pending_fields_tx(
    tx: &Transaction<'_>,
    ids: &[i64],
    assignments: &str,
    first: i64,
    second: i64,
) -> Result<()> {
    if ids.is_empty() {
        return Ok(());
    }
    let sql = format!(
        "UPDATE quality_pending SET {assignments} WHERE state = 'awaiting_probe' AND id IN ({})",
        pending_in_clause(ids)
    );
    let mut values: Vec<rusqlite::types::Value> = Vec::with_capacity(ids.len() + 2);
    values.push(rusqlite::types::Value::Integer(first));
    values.push(rusqlite::types::Value::Integer(second));
    values.extend(ids.iter().map(|id| rusqlite::types::Value::Integer(*id)));
    tx.execute(&sql, rusqlite::params_from_iter(values))?;
    Ok(())
}

/// 更新 pending 行状态、到期时间与更新时间。保留 attempts 与 guard_scope。
fn update_pending_state_tx(
    tx: &Transaction<'_>,
    ids: &[i64],
    state: &str,
    next_due: i64,
    now: i64,
) -> Result<()> {
    if ids.is_empty() {
        return Ok(());
    }
    let sql = format!(
        "UPDATE quality_pending SET state = ?, next_due = ?, updated_at = ? WHERE id IN ({})",
        pending_in_clause(ids)
    );
    let mut values: Vec<rusqlite::types::Value> = Vec::with_capacity(ids.len() + 3);
    values.push(rusqlite::types::Value::Text(state.to_string()));
    values.push(rusqlite::types::Value::Integer(next_due));
    values.push(rusqlite::types::Value::Integer(now));
    values.extend(ids.iter().map(|id| rusqlite::types::Value::Integer(*id)));
    tx.execute(&sql, rusqlite::params_from_iter(values))?;
    Ok(())
}

fn all_pending_conn(conn: &Connection, filter_source: Option<&str>) -> Result<Vec<PendingRow>> {
    match filter_source {
        Some(source_id) => {
            let mut stmt = conn.prepare(PENDING_FOR_SOURCE_QUERY)?;
            let rows = stmt.query_map(params![source_id], decode_pending)?;
            let mut pending = Vec::new();
            for row in rows {
                pending.push(row?);
            }
            Ok(pending)
        }
        None => pending_rows_query(conn, ALL_PENDING_QUERY, None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    use rusqlite::{params, Transaction};

    use crate::db::{self, SharedConn};
    use crate::quality::identity::PENDING_PAYLOAD_VERSION;
    use crate::subscription::{PlannedChannel, PlannedGroup};

    struct Fixture {
        dir: PathBuf,
        conn: SharedConn,
        store: TaskStore,
    }

    impl Fixture {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!("tvb-task-store-{}", uuid::Uuid::new_v4()));
            let conn = db::connect(&dir.join("test.db")).expect("连接临时库");
            let store = TaskStore::new(conn.clone());
            Self { dir, conn, store }
        }

        fn tx<T>(
            &self,
            run: impl FnOnce(&Transaction<'_>) -> anyhow::Result<T>,
        ) -> anyhow::Result<T> {
            let mut conn = self.conn.lock().unwrap_or_else(|error| error.into_inner());
            let tx = conn.transaction()?;
            let value = run(&tx)?;
            tx.commit()?;
            Ok(value)
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn pending_row(
        source_id: &str,
        incarnation: &str,
        planned_key: &str,
        generation: u64,
    ) -> NewPending {
        NewPending {
            source_id: source_id.into(),
            incarnation: incarnation.into(),
            generation,
            kind: PendingKind::New,
            existing_gid: String::new(),
            existing_cid: String::new(),
            existing_key: String::new(),
            existing_url_hash: String::new(),
            planned_key: planned_key.into(),
            candidate_fingerprint: format!("fp-{planned_key}"),
            payload_version: PENDING_PAYLOAD_VERSION,
            payload: format!("{{\"payload\":\"{planned_key}\"}}"),
            plan_hash: "plan".into(),
            state: PendingState::AwaitingProbe,
            attempts: 0,
            guard_scope: GuardScope::Source,
            next_due: 100,
        }
    }

    fn source_state(
        source_id: &str,
        incarnation: &str,
        generation: u64,
        plan_hash: &str,
    ) -> SourceState {
        SourceState {
            source_id: source_id.into(),
            incarnation: incarnation.into(),
            generation,
            plan_hash: plan_hash.into(),
            resync_due: 0,
            recovery_attempts: 0,
            recovery_next_due: 0,
            updated_at: 10,
        }
    }

    fn ledger_row(
        source_id: &str,
        incarnation: &str,
        fingerprint: &str,
        status: LedgerStatus,
        checked_at: i64,
    ) -> LedgerRow {
        LedgerRow {
            source_id: source_id.into(),
            incarnation: incarnation.into(),
            candidate_fingerprint: fingerprint.into(),
            source_key: format!("key-{fingerprint}"),
            url_hash: format!("url-{fingerprint}"),
            rule_hash: "rule".into(),
            probe_fingerprint: "probe".into(),
            status,
            attempts: 2,
            checked_at,
            next_check_at: checked_at.saturating_add(300),
            measurement: format!("{{\"fingerprint\":\"{fingerprint}\"}}"),
        }
    }

    #[test]
    fn enum_strings_roundtrip_and_reject_unknown() {
        for state in [
            PendingState::AwaitingProbe,
            PendingState::AwaitingRetry,
            PendingState::Held,
        ] {
            assert_eq!(PendingState::parse(state.as_str()), Some(state));
        }
        assert_eq!(PendingState::parse("bogus"), None);
        assert_eq!(PendingState::AwaitingProbe.as_str(), "awaiting_probe");
        assert_eq!(PendingState::AwaitingRetry.as_str(), "awaiting_retry");
        assert_eq!(PendingState::Held.as_str(), "held");

        for scope in [GuardScope::Source, GuardScope::All] {
            assert_eq!(GuardScope::parse(scope.as_str()), Some(scope));
        }
        assert_eq!(GuardScope::parse("bogus"), None);
        assert_eq!(GuardScope::Source.as_str(), "source");
        assert_eq!(GuardScope::All.as_str(), "all");

        for status in [
            LedgerStatus::Measured,
            LedgerStatus::Admitted,
            LedgerStatus::Kept,
            LedgerStatus::Rejected,
            LedgerStatus::Removed,
            LedgerStatus::Held,
            LedgerStatus::RemovalPaused,
            LedgerStatus::Skipped,
        ] {
            assert_eq!(LedgerStatus::parse(status.as_str()), Some(status));
        }
        assert_eq!(LedgerStatus::parse("bogus"), None);
        assert_eq!(LedgerStatus::Measured.as_str(), "measured");
        assert_eq!(LedgerStatus::Admitted.as_str(), "admitted");
        assert_eq!(LedgerStatus::Kept.as_str(), "kept");
        assert_eq!(LedgerStatus::Rejected.as_str(), "rejected");
        assert_eq!(LedgerStatus::Removed.as_str(), "removed");
        assert_eq!(LedgerStatus::Held.as_str(), "held");
        assert_eq!(LedgerStatus::RemovalPaused.as_str(), "removal_paused");
        assert_eq!(LedgerStatus::Skipped.as_str(), "skipped");
    }

    #[test]
    fn replace_source_pending_is_atomic_replacement() {
        let fixture = Fixture::new();
        fixture
            .tx(|tx| {
                TaskStore::replace_source_pending_tx(
                    tx,
                    "s1",
                    &[
                        pending_row("s1", "i1", "a", 1),
                        pending_row("s1", "i1", "b", 1),
                    ],
                )
            })
            .expect("首次写入");
        let first = fixture.store.pending_for_source("s1").expect("查询");
        assert_eq!(first.len(), 2);
        let first_a = first.iter().find(|row| row.planned_key == "a").unwrap();
        let first_b = first.iter().find(|row| row.planned_key == "b").unwrap();
        assert!(first_b.id > first_a.id, "按插入顺序分配 id");

        let mut replacement = pending_row("s1", "i1", "c", 2);
        replacement.kind = PendingKind::UrlChange;
        replacement.existing_gid = "g".into();
        replacement.existing_cid = "c-old".into();
        replacement.existing_key = "old-key".into();
        replacement.existing_url_hash = "old-url".into();
        replacement.candidate_fingerprint = "fp-c".into();
        replacement.payload = "{\"payload\":\"c\"}".into();
        replacement.state = PendingState::AwaitingRetry;
        replacement.attempts = 1;
        replacement.guard_scope = GuardScope::All;
        replacement.next_due = 99;
        fixture
            .tx(|tx| TaskStore::replace_source_pending_tx(tx, "s1", &[replacement]))
            .expect("替换");

        let after = fixture.store.pending_for_source("s1").expect("查询");
        assert_eq!(after.len(), 1, "旧行必须整体替换");
        let row = &after[0];
        assert_ne!(row.id, first_a.id);
        assert_eq!(row.source_id, "s1");
        assert_eq!(row.incarnation, "i1");
        assert_eq!(row.generation, 2);
        assert_eq!(row.kind, PendingKind::UrlChange);
        assert_eq!(row.existing_gid, "g");
        assert_eq!(row.existing_cid, "c-old");
        assert_eq!(row.existing_key, "old-key");
        assert_eq!(row.existing_url_hash, "old-url");
        assert_eq!(row.planned_key, "c");
        assert_eq!(row.candidate_fingerprint, "fp-c");
        assert_eq!(row.payload_version, PENDING_PAYLOAD_VERSION);
        assert_eq!(row.payload, "{\"payload\":\"c\"}");
        assert_eq!(row.plan_hash, "plan");
        assert_eq!(row.state, PendingState::AwaitingRetry);
        assert_eq!(row.attempts, 1);
        assert_eq!(row.guard_scope, GuardScope::All);
        assert_eq!(row.next_due, 99);
        assert!(row.updated_at > 0, "updated_at 使用写入时刻");

        // 唯一索引冲突使替换失败时，旧行必须保留（由事务回滚保证）。
        let failure = fixture
            .tx(|tx| {
                TaskStore::replace_source_pending_tx(
                    tx,
                    "s1",
                    &[
                        pending_row("s1", "i1", "d", 3),
                        pending_row("s1", "i1", "d", 3),
                    ],
                )
            })
            .expect_err("重复身份必须失败");
        assert!(!failure.to_string().is_empty());
        let restored = fixture.store.pending_for_source("s1").expect("查询");
        assert_eq!(restored, after, "替换失败时旧行必须保留");
    }

    #[test]
    fn due_query_uses_pending_due_index_and_source_query_uses_source_index() {
        let fixture = Fixture::new();
        let conn = fixture
            .conn
            .lock()
            .unwrap_or_else(|error| error.into_inner());

        let mut due = conn
            .prepare(&format!("EXPLAIN QUERY PLAN {DUE_PENDING_QUERY}"))
            .expect("准备 due 查询计划");
        let details: Vec<String> = due
            .query_map(params![100i64], |row| row.get::<_, String>(3))
            .expect("查询计划")
            .map(|row| row.expect("行"))
            .collect();
        assert!(
            details
                .iter()
                .any(|detail| detail.contains("quality_pending_due")),
            "due 查询必须使用 quality_pending_due: {details:?}"
        );

        let mut source = conn
            .prepare(&format!("EXPLAIN QUERY PLAN {PENDING_FOR_SOURCE_QUERY}"))
            .expect("准备源查询计划");
        let details: Vec<String> = source
            .query_map(params!["s1"], |row| row.get::<_, String>(3))
            .expect("查询计划")
            .map(|row| row.expect("行"))
            .collect();
        assert!(
            details
                .iter()
                .any(|detail| detail.contains("quality_pending_source")),
            "源查询必须使用 quality_pending_source: {details:?}"
        );
    }

    #[test]
    fn bump_generation_updates_state_and_pending_rows() {
        let fixture = Fixture::new();
        fixture
            .tx(|tx| {
                TaskStore::put_source_state_tx(tx, &source_state("s1", "i1", 1, "old"))?;
                TaskStore::put_source_state_tx(tx, &source_state("s2", "i2", 5, "keep"))?;
                TaskStore::replace_source_pending_tx(tx, "s1", &[pending_row("s1", "i1", "a", 1)])?;
                TaskStore::replace_source_pending_tx(tx, "s2", &[pending_row("s2", "i2", "b", 5)])
            })
            .expect("准备数据");

        let generation = fixture
            .tx(|tx| TaskStore::bump_generation_tx(tx, "s1", Some("new"), 1234))
            .expect("自增");
        assert_eq!(generation, 2);
        let state = fixture.store.source_state("s1").expect("查询").unwrap();
        assert_eq!(state.generation, 2);
        assert_eq!(state.plan_hash, "new");
        assert_eq!(state.updated_at, 1234);
        let pending = fixture.store.pending_for_source("s1").expect("查询");
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].generation, 2);

        let other_state = fixture.store.source_state("s2").expect("查询").unwrap();
        assert_eq!(other_state.generation, 5);
        assert_eq!(other_state.plan_hash, "keep");
        let other_pending = fixture.store.pending_for_source("s2").expect("查询");
        assert_eq!(other_pending[0].generation, 5);

        // 不传 plan_hash 时保留旧值。
        let generation = fixture
            .tx(|tx| TaskStore::bump_generation_tx(tx, "s1", None, 1235))
            .expect("自增");
        assert_eq!(generation, 3);
        let state = fixture.store.source_state("s1").expect("查询").unwrap();
        assert_eq!(state.plan_hash, "new");
        assert_eq!(state.updated_at, 1235);
        let pending = fixture.store.pending_for_source("s1").expect("查询");
        assert_eq!(pending[0].generation, 3);
    }

    #[test]
    fn ledger_key_includes_incarnation() {
        let fixture = Fixture::new();
        let first = ledger_row("s1", "i1", "fp", LedgerStatus::Admitted, 100);
        let second = ledger_row("s1", "i2", "fp", LedgerStatus::Measured, 200);
        fixture
            .tx(|tx| {
                TaskStore::ledger_put_tx(tx, &first)?;
                TaskStore::ledger_put_tx(tx, &second)
            })
            .expect("写入账本");

        let got_first = fixture
            .tx(|tx| TaskStore::ledger_get_tx(tx, "s1", "i1", "fp"))
            .expect("查询")
            .expect("i1 存在");
        assert_eq!(got_first, first);
        let got_second = fixture
            .tx(|tx| TaskStore::ledger_get_tx(tx, "s1", "i2", "fp"))
            .expect("查询")
            .expect("i2 存在");
        assert_eq!(got_second, second);
        let missing = fixture
            .tx(|tx| TaskStore::ledger_get_tx(tx, "s1", "i3", "fp"))
            .expect("查询");
        assert!(missing.is_none());

        let mut updated = second.clone();
        updated.status = LedgerStatus::Rejected;
        updated.attempts = 4;
        fixture
            .tx(|tx| TaskStore::ledger_put_tx(tx, &updated))
            .expect("更新账本");
        let got_second = fixture
            .tx(|tx| TaskStore::ledger_get_tx(tx, "s1", "i2", "fp"))
            .expect("查询")
            .expect("i2 存在");
        assert_eq!(got_second, updated, "相同主键必须更新而不是新增");
        let got_first = fixture
            .tx(|tx| TaskStore::ledger_get_tx(tx, "s1", "i1", "fp"))
            .expect("查询")
            .expect("i1 存在");
        assert_eq!(got_first, first, "不同 incarnation 互不影响");
    }

    #[test]
    fn unknown_stored_enum_values_decode_as_error() {
        let fixture = Fixture::new();
        fixture
            .tx(|tx| {
                TaskStore::replace_source_pending_tx(tx, "s1", &[pending_row("s1", "i1", "a", 1)])
            })
            .expect("准备 pending");
        let id = fixture.store.pending_for_source("s1").expect("查询")[0].id;
        for (column, original) in [
            ("kind", "new"),
            ("state", "awaiting_probe"),
            ("guard_scope", "source"),
        ] {
            fixture
                .tx(|tx| {
                    tx.execute(
                        &format!("UPDATE quality_pending SET {column} = 'bogus' WHERE id = ?1"),
                        params![id],
                    )?;
                    Ok(())
                })
                .expect("写入未知值");
            let error = fixture
                .store
                .pending_for_source("s1")
                .expect_err("未知值必须返回错误");
            assert!(
                error.to_string().contains("bogus"),
                "{column} 未知值错误应包含原值: {error:#}"
            );
            assert!(fixture.store.all_pending().is_err());
            fixture
                .tx(|tx| {
                    tx.execute(
                        &format!("UPDATE quality_pending SET {column} = ?1 WHERE id = ?2"),
                        params![original, id],
                    )?;
                    Ok(())
                })
                .expect("恢复合法值");
        }
        // 未知 kind 也不能静默当 New。
        fixture
            .tx(|tx| {
                tx.execute(
                    "UPDATE quality_pending SET kind = 'unknown_kind' WHERE id = ?1",
                    params![id],
                )?;
                Ok(())
            })
            .expect("写入未知 kind");
        assert!(fixture.store.pending_for_source("s1").is_err());
        assert!(fixture.store.all_pending().is_err());

        fixture
            .tx(|tx| {
                TaskStore::ledger_put_tx(
                    tx,
                    &ledger_row("s1", "i1", "fp", LedgerStatus::Measured, 10),
                )
            })
            .expect("准备账本");
        fixture
            .tx(|tx| {
                tx.execute(
                    "UPDATE quality_ledger SET status = 'bogus' WHERE candidate_fingerprint = 'fp'",
                    [],
                )?;
                Ok(())
            })
            .expect("写入未知账本状态");
        let error = fixture
            .tx(|tx| TaskStore::ledger_get_tx(tx, "s1", "i1", "fp"))
            .expect_err("未知账本状态必须返回错误");
        assert!(error.to_string().contains("bogus"), "{error:#}");
    }

    #[test]
    fn prune_skips_pending_referenced_rows_and_respects_cutoff() {
        let fixture = Fixture::new();
        let referenced = ledger_row("s1", "i1", "fp1", LedgerStatus::Admitted, 100);
        let unreferenced = ledger_row("s1", "i1", "fp2", LedgerStatus::Rejected, 150);
        let fresh = ledger_row("s1", "i1", "fp3", LedgerStatus::Admitted, 250);
        let mut pending = pending_row("s1", "i1", "a", 1);
        pending.candidate_fingerprint = "fp1".into();
        fixture
            .tx(|tx| {
                TaskStore::replace_source_pending_tx(tx, "s1", &[pending])?;
                TaskStore::ledger_put_tx(tx, &referenced)?;
                TaskStore::ledger_put_tx(tx, &unreferenced)?;
                TaskStore::ledger_put_tx(tx, &fresh)
            })
            .expect("准备数据");

        let deleted = fixture.store.ledger_prune_batch(200, 10).expect("裁剪");
        assert_eq!(deleted, 1, "只删除 cutoff 前且未被 pending 引用的行");
        assert_eq!(
            fixture
                .tx(|tx| TaskStore::ledger_get_tx(tx, "s1", "i1", "fp1"))
                .expect("查询"),
            Some(referenced)
        );
        assert!(fixture
            .tx(|tx| TaskStore::ledger_get_tx(tx, "s1", "i1", "fp2"))
            .expect("查询")
            .is_none());
        assert_eq!(
            fixture
                .tx(|tx| TaskStore::ledger_get_tx(tx, "s1", "i1", "fp3"))
                .expect("查询"),
            Some(fresh)
        );
    }

    #[test]
    fn payload_roundtrip_and_version_constant() {
        assert_eq!(PENDING_PAYLOAD_VERSION, 1);
        let payload = PendingPayload {
            channel: PlannedChannel {
                key: "k".into(),
                id_base: "id".into(),
                name: "频道".into(),
                source_name: "源名".into(),
                rule_key: "rule".into(),
                output_hidden: false,
                match_rule: String::new(),
                url: "http://up/live.m3u8".into(),
                source_group: "体育".into(),
                target: "group:体育".into(),
                tvg_id: Some("tvg".into()),
                tvg_name: Some("tvg-name".into()),
                tvg_logo: Some("http://up/logo.png".into()),
                headers: vec![serde_json::json!({
                    "name": "Referer",
                    "value": "https://example.test/"
                })],
                dash: true,
            },
            group: PlannedGroup {
                original: "体育".into(),
                target: "group:体育".into(),
                name: "体育".into(),
                merge_id: String::new(),
                count: 3,
                quality: Some(crate::config::model::QualityOverride {
                    enabled: Some(true),
                    min_speed_mib: Some(1.5),
                    ..Default::default()
                }),
            },
        };
        let encoded = serde_json::to_string(&payload).expect("序列化");
        let decoded: PendingPayload = serde_json::from_str(&encoded).expect("反序列化");
        assert_eq!(decoded, payload);
    }

    #[test]
    fn stored_measurement_complete_defaults_true_when_missing() {
        assert!(
            StoredMeasurement::default().complete,
            "Default 也必须按 true 处理 complete"
        );
        let json = serde_json::json!({
            "reachable": true,
            "probe_error": false,
            "error": null,
            "http_status": 200,
            "delay_ms": 12,
            "speed_mib": 3.5,
            "width": 1280,
            "height": 720,
            "bytes": 4096
        });
        let measurement: StoredMeasurement =
            serde_json::from_value(json).expect("缺少 complete 时默认 true");
        assert!(measurement.complete);
        let mut incomplete = measurement.clone();
        incomplete.complete = false;
        incomplete.error = Some("timeout".into());
        let encoded = serde_json::to_string(&incomplete).expect("序列化");
        let decoded: StoredMeasurement = serde_json::from_str(&encoded).expect("反序列化");
        assert_eq!(decoded, incomplete);
        assert!(!decoded.complete);
    }

    #[test]
    fn retry_backoff_starts_at_sixty_and_caps_at_one_hour() {
        assert_eq!(retry_backoff_secs(1), 60);
        assert_eq!(retry_backoff_secs(2), 120);
        assert_eq!(retry_backoff_secs(10), 3600);
        assert_eq!(retry_backoff_secs(0), 60);
        assert_eq!(retry_backoff_secs(4), 480);
    }

    #[test]
    fn reprobe_reset_renew_and_state_mutations_follow_rules() {
        let fixture = Fixture::new();
        fixture
            .tx(|tx| {
                TaskStore::put_source_state_tx(tx, &source_state("s1", "i1", 4, "plan"))?;
                let mut probe = pending_row("s1", "i1", "a", 4);
                probe.state = PendingState::AwaitingProbe;
                probe.attempts = 3;
                probe.next_due = 100;
                let mut retry = pending_row("s1", "i1", "b", 4);
                retry.state = PendingState::AwaitingRetry;
                retry.attempts = 2;
                retry.guard_scope = GuardScope::All;
                retry.next_due = 300;
                TaskStore::replace_source_pending_tx(tx, "s1", &[probe, retry])
            })
            .expect("准备 pending");
        let before = fixture.store.pending_for_source("s1").expect("查询");
        let id_a = before.iter().find(|row| row.planned_key == "a").unwrap().id;
        let id_b = before.iter().find(|row| row.planned_key == "b").unwrap().id;

        fixture
            .tx(|tx| TaskStore::renew_lease_tx(tx, &[id_a, id_b], 999, 500))
            .expect("续租");
        let rows = fixture.store.pending_for_source("s1").expect("查询");
        let row_a = rows.iter().find(|row| row.id == id_a).unwrap();
        assert_eq!((row_a.next_due, row_a.updated_at), (999, 500));
        let row_b = rows.iter().find(|row| row.id == id_b).unwrap();
        assert_eq!(row_b, before.iter().find(|row| row.id == id_b).unwrap());

        fixture
            .tx(|tx| {
                TaskStore::reset_pending_for_reprobe_tx(
                    tx,
                    "s1",
                    &[(id_a, "fp-a2".into()), (id_b, "fp-b2".into())],
                    700,
                )
            })
            .expect("重置重新探测");
        let rows = fixture.store.pending_for_source("s1").expect("查询");
        let row_a = rows.iter().find(|row| row.id == id_a).unwrap();
        assert_eq!(row_a.candidate_fingerprint, "fp-a2");
        assert_eq!(row_a.state, PendingState::AwaitingRetry);
        assert_eq!(row_a.attempts, 0);
        assert_eq!(row_a.next_due, 700);
        assert_eq!(row_a.generation, 4);
        assert_eq!(row_a.updated_at, 700);
        let row_b = rows.iter().find(|row| row.id == id_b).unwrap();
        assert_eq!(row_b.candidate_fingerprint, "fp-b2");
        assert_eq!(row_b.guard_scope, GuardScope::All, "原 guard 范围保留");

        fixture
            .tx(|tx| {
                TaskStore::set_pending_state_tx(
                    tx,
                    id_a,
                    PendingState::Held,
                    2,
                    GuardScope::All,
                    800,
                    750,
                )
            })
            .expect("设置状态");
        let rows = fixture.store.pending_for_source("s1").expect("查询");
        let row_a = rows.iter().find(|row| row.id == id_a).unwrap();
        assert_eq!(row_a.state, PendingState::Held);
        assert_eq!(row_a.attempts, 2);
        assert_eq!(row_a.guard_scope, GuardScope::All);
        assert_eq!(row_a.next_due, 800);
        assert_eq!(row_a.updated_at, 750);

        fixture
            .tx(|tx| TaskStore::delete_pending_tx(tx, id_b))
            .expect("删除 pending");
        let rows = fixture.store.pending_for_source("s1").expect("查询");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, id_a);
    }

    #[test]
    fn source_state_queries_and_deletes() {
        let fixture = Fixture::new();
        fixture
            .tx(|tx| {
                TaskStore::put_source_state_tx(tx, &source_state("s2", "i2", 2, "p2"))?;
                TaskStore::put_source_state_tx(tx, &source_state("s1", "i1", 1, "p1"))
            })
            .expect("写入源状态");
        assert_eq!(
            fixture
                .store
                .source_state("s1")
                .expect("查询")
                .unwrap()
                .generation,
            1
        );
        assert!(fixture
            .store
            .source_state("missing")
            .expect("查询")
            .is_none());
        assert_eq!(fixture.store.source_generation_for("s1"), 1);
        assert_eq!(fixture.store.source_generation_for("missing"), 0);

        let all = fixture
            .tx(|tx| TaskStore::source_states_tx(tx, None))
            .expect("查询");
        assert_eq!(
            all.iter()
                .map(|state| state.source_id.as_str())
                .collect::<Vec<_>>(),
            vec!["s1", "s2"]
        );
        let filtered = fixture
            .tx(|tx| TaskStore::source_states_tx(tx, Some("s2")))
            .expect("查询");
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].source_id, "s2");

        fixture
            .tx(|tx| TaskStore::delete_source_state_tx(tx, "s1"))
            .expect("删除");
        assert!(fixture.store.source_state("s1").expect("查询").is_none());
        assert_eq!(fixture.store.source_generation_for("s1"), 0);
        assert!(fixture.store.source_state("s2").expect("查询").is_some());
    }

    #[test]
    fn pending_queries_filter_due_and_sources() {
        let fixture = Fixture::new();
        let mut first = pending_row("s1", "i1", "a", 1);
        first.state = PendingState::AwaitingProbe;
        first.next_due = 100;
        let mut second = pending_row("s1", "i1", "b", 1);
        second.state = PendingState::AwaitingRetry;
        second.next_due = 500;
        let mut third = pending_row("s2", "i2", "c", 2);
        third.state = PendingState::Held;
        third.next_due = 200;
        fixture
            .tx(|tx| {
                TaskStore::replace_source_pending_tx(tx, "s1", &[first, second])?;
                TaskStore::replace_source_pending_tx(tx, "s2", &[third])
            })
            .expect("准备 pending");

        assert_eq!(
            fixture.store.pending_sources().expect("查询"),
            vec!["s1".to_string(), "s2".to_string()]
        );
        assert!(fixture.store.due_pending(99).expect("查询").is_empty());
        let due = fixture.store.due_pending(150).expect("查询");
        assert_eq!(
            due.iter()
                .map(|row| row.planned_key.as_str())
                .collect::<Vec<_>>(),
            vec!["a"]
        );
        let due = fixture.store.due_pending(250).expect("查询");
        assert_eq!(
            due.iter()
                .map(|row| row.planned_key.as_str())
                .collect::<Vec<_>>(),
            vec!["a", "c"]
        );

        let all = fixture.store.all_pending().expect("查询");
        assert_eq!(all.len(), 3);
        let s2 = fixture
            .tx(|tx| TaskStore::all_pending_tx(tx, Some("s2")))
            .expect("查询");
        assert_eq!(s2.len(), 1);
        assert_eq!(s2[0].planned_key, "c");
        let all_tx = fixture
            .tx(|tx| TaskStore::all_pending_tx(tx, None))
            .expect("查询");
        assert_eq!(all_tx.len(), 3);
    }

    #[test]
    fn clear_helpers_remove_expected_rows() {
        let fixture = Fixture::new();
        fixture
            .tx(|tx| {
                TaskStore::put_source_state_tx(tx, &source_state("s1", "i1", 1, "p1"))?;
                TaskStore::replace_source_pending_tx(tx, "s1", &[pending_row("s1", "i1", "a", 1)])?;
                TaskStore::replace_source_pending_tx(tx, "s2", &[pending_row("s2", "i2", "b", 1)])?;
                TaskStore::ledger_put_tx(
                    tx,
                    &ledger_row("s1", "i1", "fp1", LedgerStatus::Admitted, 10),
                )?;
                TaskStore::ledger_put_tx(
                    tx,
                    &ledger_row("s2", "i2", "fp2", LedgerStatus::Admitted, 10),
                )?;
                TaskStore::clear_source_pending_tx(tx, "s1")
            })
            .expect("清理源 pending");
        assert!(fixture
            .store
            .pending_for_source("s1")
            .expect("查询")
            .is_empty());
        assert_eq!(
            fixture.store.pending_for_source("s2").expect("查询").len(),
            1
        );

        fixture
            .tx(|tx| TaskStore::clear_source_ledger_tx(tx, "s1"))
            .expect("清理源账本");
        assert!(fixture
            .tx(|tx| TaskStore::ledger_get_tx(tx, "s1", "i1", "fp1"))
            .expect("查询")
            .is_none());
        assert!(fixture
            .tx(|tx| TaskStore::ledger_get_tx(tx, "s2", "i2", "fp2"))
            .expect("查询")
            .is_some());

        fixture
            .tx(TaskStore::clear_all_pending_ledger_tx)
            .expect("全部清理");
        assert!(fixture.store.all_pending().expect("查询").is_empty());
        assert!(fixture
            .tx(|tx| TaskStore::ledger_get_tx(tx, "s2", "i2", "fp2"))
            .expect("查询")
            .is_none());
        assert!(
            fixture.store.source_state("s1").expect("查询").is_some(),
            "清理 pending/ledger 不改源状态"
        );
    }
}

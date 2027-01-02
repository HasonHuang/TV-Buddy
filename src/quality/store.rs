//! 质量结果持久化：每个稳定键保留最近一条。

use anyhow::Result;
use rusqlite::{params, params_from_iter, types::Value, OptionalExtension, Row, Transaction};

use crate::db::SharedConn;

const COLUMNS: &str = "key, scope, source_id, source_key, gid, cid, name, target_group, url_hash, action, reason, ok, delay_ms, speed_kib, width, height, http_status, checked_at, next_check_at, first_fail_at, rule_hash, run_id, updated_at_ms, url, measured_at, cached, source_generation, attempts, guard_scope, source_name, source_group, tvg_id";

/// 一条质量结果。前后端共享的稳定字段。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct QualityResult {
    pub key: String,
    pub scope: String,
    pub source_id: String,
    pub source_key: String,
    pub gid: String,
    pub cid: String,
    pub name: String,
    pub target_group: String,
    pub url_hash: String,
    pub action: String,
    pub reason: String,
    pub ok: bool,
    pub delay_ms: Option<u32>,
    pub speed_kib: Option<u32>,
    pub width: Option<u16>,
    pub height: Option<u16>,
    pub http_status: Option<u16>,
    pub checked_at: i64,
    pub next_check_at: i64,
    pub first_fail_at: Option<i64>,
    pub rule_hash: String,
    pub run_id: String,
    pub updated_at_ms: i64,
    /// 频道地址。用于结果页复制；被移除或拒绝的频道也能取回。
    pub url: String,
    /// 真实测量时间。非探测事件用事件时间。
    pub measured_at: i64,
    /// 判定是否复用通过测量。
    pub cached: bool,
    /// 判定对应的源代次。手动频道用 0。
    pub source_generation: u64,
    /// 失败或暂停重试次数。通过时归零。
    pub attempts: u32,
    /// 产生 held 或 removal_paused 的 guard 范围。
    pub guard_scope: String,
    /// 上游原始名称，供孤儿恢复重新匹配名称规则。
    pub source_name: String,
    /// 上游原始分组名，供孤儿恢复重新匹配规则。
    pub source_group: String,
    /// 上游 tvg_id，供孤儿恢复重建定位键。
    pub tvg_id: String,
}

/// 结果查询条件。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct QualityFilter {
    pub source_id: Option<String>,
    pub gid: Option<String>,
    pub cid: Option<String>,
    pub action: Option<String>,
    pub reason: Option<String>,
    pub q: Option<String>,
    pub limit: usize,
    pub offset: usize,
}

/// 状态页统计。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct QualityCounts {
    pub admitted: usize,
    pub removed_7d: usize,
    pub probe_errors_7d: usize,
}

/// 结果仓库。
pub struct QualityStore {
    conn: SharedConn,
}

impl QualityStore {
    pub fn new(conn: SharedConn) -> Self {
        Self { conn }
    }

    /// 写入一条结果。同一键只保留最新值。
    pub fn upsert(&self, item: &QualityResult) -> Result<()> {
        let conn = self.conn.lock().unwrap_or_else(|error| error.into_inner());
        upsert_conn(&conn, item)
    }

    /// 在一个新事务里批量写入。
    pub fn upsert_many(&self, items: &[QualityResult]) -> Result<()> {
        if items.is_empty() {
            return Ok(());
        }
        let mut conn = self.conn.lock().unwrap_or_else(|error| error.into_inner());
        let tx = conn.transaction()?;
        self.upsert_many_tx(&tx, items)?;
        tx.commit()?;
        Ok(())
    }

    /// 调用方已持有事务时批量写入。
    pub fn upsert_many_tx(&self, tx: &Transaction<'_>, items: &[QualityResult]) -> Result<()> {
        for item in items {
            upsert_tx(tx, item)?;
        }
        Ok(())
    }

    /// 同步移动频道后刷新结果中的位置字段。
    pub fn update_sync_locations(
        &self,
        source_id: &str,
        locations: &[(String, String, String, String)],
    ) -> Result<()> {
        if locations.is_empty() {
            return Ok(());
        }
        let mut conn = self.conn.lock().unwrap_or_else(|error| error.into_inner());
        let tx = conn.transaction()?;
        for (source_key, gid, cid, group_name) in locations {
            tx.execute(
                "UPDATE quality_results SET gid = ?1, cid = ?2, target_group = ?3 WHERE source_id = ?4 AND source_key = ?5 AND scope = 'sync'",
                params![gid, cid, group_name, source_id, source_key],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn get(&self, key: &str) -> Result<Option<QualityResult>> {
        let conn = self.conn.lock().unwrap_or_else(|error| error.into_inner());
        conn.query_row(
            &format!("SELECT {COLUMNS} FROM quality_results WHERE key = ?1"),
            params![key],
            row_to_result,
        )
        .optional()
        .map_err(Into::into)
    }

    /// 某源全部结果里的最大源代次。没有结果时返回 0。
    pub fn max_source_generation(&self, source_id: &str) -> Result<u64> {
        let conn = self.conn.lock().unwrap_or_else(|error| error.into_inner());
        let value: Option<i64> = conn.query_row(
            "SELECT MAX(source_generation) FROM quality_results WHERE source_id = ?1",
            params![source_id],
            |row| row.get(0),
        )?;
        Ok(value
            .and_then(|value| u64::try_from(value).ok())
            .unwrap_or(0))
    }

    pub fn list(&self, filter: &QualityFilter) -> Result<(usize, Vec<QualityResult>)> {
        let (where_sql, values) = filter_sql(filter);
        let limit = if filter.limit == 0 {
            50
        } else {
            filter.limit.min(500)
        };
        let conn = self.conn.lock().unwrap_or_else(|error| error.into_inner());
        let total: i64 = conn.query_row(
            &format!("SELECT COUNT(*) FROM quality_results {where_sql}"),
            params_from_iter(values.iter()),
            |row| row.get(0),
        )?;
        let query = format!(
            "SELECT {COLUMNS} FROM quality_results {where_sql} ORDER BY checked_at DESC, key ASC LIMIT ? OFFSET ?"
        );
        let mut page_values = values;
        page_values.push(Value::Integer(limit as i64));
        page_values.push(Value::Integer(filter.offset as i64));
        let mut statement = conn.prepare(&query)?;
        let items = statement
            .query_map(params_from_iter(page_values.iter()), row_to_result)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok((usize::try_from(total).unwrap_or(usize::MAX), items))
    }

    /// 按结果键批量读取。键不存在时跳过。
    pub fn get_many(
        &self,
        keys: &[String],
    ) -> Result<std::collections::HashMap<String, QualityResult>> {
        let mut out = std::collections::HashMap::new();
        if keys.is_empty() {
            return Ok(out);
        }
        let mut seen = std::collections::HashSet::new();
        let mut unique: Vec<&str> = Vec::with_capacity(keys.len());
        for key in keys {
            if seen.insert(key.as_str()) {
                unique.push(key.as_str());
            }
        }
        let conn = self.conn.lock().unwrap_or_else(|error| error.into_inner());
        for chunk in unique.chunks(400) {
            let placeholders = std::iter::repeat_n("?", chunk.len())
                .collect::<Vec<_>>()
                .join(",");
            let sql =
                format!("SELECT {COLUMNS} FROM quality_results WHERE key IN ({placeholders})");
            let mut statement = conn.prepare(&sql)?;
            let rows =
                statement.query_map(params_from_iter(chunk.iter().copied()), row_to_result)?;
            for row in rows {
                let item = row?;
                out.insert(item.key.clone(), item);
            }
        }
        Ok(out)
    }

    /// 到期结果。`next_check_at <= now`，按到期时间升序。
    pub fn due(&self, now: i64, limit: usize) -> Result<Vec<QualityResult>> {
        let conn = self.conn.lock().unwrap_or_else(|error| error.into_inner());
        let mut statement = conn.prepare(&format!(
            "SELECT {COLUMNS} FROM quality_results
             WHERE next_check_at > 0 AND next_check_at <= ?1
             ORDER BY next_check_at ASC, checked_at ASC LIMIT ?2"
        ))?;
        let items = statement
            .query_map(params![now, limit as i64], row_to_result)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(items)
    }

    /// 删除非准入的过期结果。活跃手工隐藏行保留。返回删除行数。
    pub fn cleanup(&self, retention_days: u64, now: i64) -> Result<usize> {
        if retention_days == 0 {
            return Ok(0);
        }
        let cutoff = now.saturating_sub(
            i64::try_from(retention_days)
                .unwrap_or(i64::MAX / 86_400)
                .saturating_mul(86_400),
        );
        let conn = self.conn.lock().unwrap_or_else(|error| error.into_inner());
        Ok(conn.execute(
            "DELETE FROM quality_results \n             WHERE action != 'admitted' \n               AND NOT (scope = 'manual' AND action = 'hidden') \n               AND checked_at < ?1",
            params![cutoff],
        )?)
    }

    /// 手工频道结果。启动水合使用。
    pub fn manual_entries(&self) -> Result<Vec<QualityResult>> {
        let conn = self.conn.lock().unwrap_or_else(|error| error.into_inner());
        Self::manual_entries_conn(&conn)
    }

    /// 调用方已持有事务时读取手工结果。
    pub fn manual_entries_tx(tx: &Transaction<'_>) -> Result<Vec<QualityResult>> {
        Self::manual_entries_conn(tx)
    }

    fn manual_entries_conn(conn: &rusqlite::Connection) -> Result<Vec<QualityResult>> {
        let mut statement = conn.prepare(&format!(
            "SELECT {COLUMNS} FROM quality_results WHERE scope = 'manual'"
        ))?;
        let items = statement
            .query_map([], row_to_result)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(items)
    }

    pub fn counts(&self, since: i64) -> Result<QualityCounts> {
        let conn = self.conn.lock().unwrap_or_else(|error| error.into_inner());
        let admitted: i64 = conn.query_row(
            "SELECT COUNT(*) FROM quality_results WHERE action = 'admitted'",
            [],
            |row| row.get(0),
        )?;
        let removed_7d: i64 = conn.query_row(
            "SELECT COUNT(*) FROM quality_results WHERE action = 'removed' AND checked_at >= ?1",
            params![since],
            |row| row.get(0),
        )?;
        let probe_errors_7d: i64 = conn.query_row(
            "SELECT COUNT(*) FROM quality_results WHERE reason = 'probe_error' AND checked_at >= ?1",
            params![since],
            |row| row.get(0),
        )?;
        Ok(QualityCounts {
            admitted: usize::try_from(admitted).unwrap_or(usize::MAX),
            removed_7d: usize::try_from(removed_7d).unwrap_or(usize::MAX),
            probe_errors_7d: usize::try_from(probe_errors_7d).unwrap_or(usize::MAX),
        })
    }

    pub fn delete(&self, key: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap_or_else(|error| error.into_inner());
        conn.execute("DELETE FROM quality_results WHERE key = ?1", params![key])?;
        Ok(())
    }

    /// 调用方已持有事务时读取一行。
    pub fn get_tx(&self, tx: &Transaction<'_>, key: &str) -> Result<Option<QualityResult>> {
        tx.query_row(
            &format!("SELECT {COLUMNS} FROM quality_results WHERE key = ?1"),
            params![key],
            row_to_result,
        )
        .optional()
        .map_err(Into::into)
    }

    /// 调用方已持有事务时删除一行。
    pub fn delete_tx(&self, tx: &Transaction<'_>, key: &str) -> Result<()> {
        tx.execute("DELETE FROM quality_results WHERE key = ?1", params![key])?;
        Ok(())
    }

    pub fn meta_get(&self, key: &str) -> Result<Option<String>> {
        let conn = self.conn.lock().unwrap_or_else(|error| error.into_inner());
        Ok(conn
            .query_row(
                "SELECT value FROM quality_meta WHERE key = ?1",
                params![key],
                |row| row.get(0),
            )
            .optional()?)
    }

    pub fn meta_set(&self, key: &str, value: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap_or_else(|error| error.into_inner());
        meta_set_conn(&conn, key, value)
    }

    pub fn meta_set_tx(&self, tx: &Transaction<'_>, key: &str, value: &str) -> Result<()> {
        meta_set_tx(tx, key, value)
    }
}

fn filter_sql(filter: &QualityFilter) -> (String, Vec<Value>) {
    let mut clauses = vec!["1 = 1".to_string()];
    let mut values = Vec::new();
    if let Some(source_id) = filter.source_id.as_deref() {
        clauses.push("source_id = ?".into());
        values.push(Value::Text(source_id.to_string()));
    }
    if let Some(gid) = filter.gid.as_deref() {
        clauses.push("gid = ?".into());
        values.push(Value::Text(gid.to_string()));
    }
    if let Some(cid) = filter.cid.as_deref() {
        clauses.push("cid = ?".into());
        values.push(Value::Text(cid.to_string()));
    }
    if let Some(action) = filter.action.as_deref() {
        clauses.push("action = ?".into());
        values.push(Value::Text(action.to_string()));
    }
    if let Some(reason) = filter.reason.as_deref() {
        clauses.push("reason = ?".into());
        values.push(Value::Text(reason.to_string()));
    }
    if let Some(q) = filter.q.as_deref().map(str::trim).filter(|q| !q.is_empty()) {
        clauses.push("(name LIKE ? OR cid LIKE ?)".into());
        values.push(Value::Text(format!("%{q}%")));
        values.push(Value::Text(format!("%{q}%")));
    }
    (format!("WHERE {}", clauses.join(" AND ")), values)
}

fn upsert_conn(conn: &rusqlite::Connection, item: &QualityResult) -> Result<()> {
    conn.execute(
        &upsert_sql(),
        params![
            item.key,
            item.scope,
            item.source_id,
            item.source_key,
            item.gid,
            item.cid,
            item.name,
            item.target_group,
            item.url_hash,
            item.action,
            item.reason,
            i64::from(item.ok),
            item.delay_ms.map(i64::from),
            item.speed_kib.map(i64::from),
            item.width.map(i64::from),
            item.height.map(i64::from),
            item.http_status.map(i64::from),
            item.checked_at,
            item.next_check_at,
            item.first_fail_at,
            item.rule_hash,
            item.run_id,
            crate::users::model::now_ms(),
            item.url.clone(),
            item.measured_at,
            i64::from(item.cached),
            i64::try_from(item.source_generation).unwrap_or(i64::MAX),
            i64::from(item.attempts),
            item.guard_scope,
            item.source_name,
            item.source_group,
            item.tvg_id,
        ],
    )?;
    Ok(())
}

fn upsert_tx(tx: &Transaction<'_>, item: &QualityResult) -> Result<()> {
    upsert_conn(tx, item)
}

fn action_rank_sql(alias: &str) -> String {
    format!(
        "CASE {alias}.action \
         WHEN 'admitted' THEN 3 WHEN 'kept' THEN 3 WHEN 'hidden' THEN 3 \
         WHEN 'removed' THEN 3 WHEN 'rejected' THEN 3 \
         WHEN 'held' THEN 2 WHEN 'removal_paused' THEN 2 WHEN 'skipped' THEN 2 \
         WHEN 'source_removed' THEN 1 ELSE 0 END"
    )
}

/// 写入 SQL：按 Spec §6.4 严格字典序比较。
///
/// 顺序为代次、测量时间、判定时间、动作优先级。
/// 动作优先级只在代次、测量时间、判定时间都相同时比较，且允许相等。
fn upsert_sql() -> String {
    let excluded_rank = action_rank_sql("excluded");
    let current_rank = action_rank_sql("quality_results");
    format!(
        "INSERT INTO quality_results ({COLUMNS}) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18,?19,?20,?21,?22,?23,?24,?25,?26,?27,?28,?29,?30,?31,?32)
         ON CONFLICT(key) DO UPDATE SET
           scope=excluded.scope, source_id=excluded.source_id, source_key=excluded.source_key,
           gid=excluded.gid, cid=excluded.cid, name=excluded.name, target_group=excluded.target_group,
           url_hash=excluded.url_hash, action=excluded.action, reason=excluded.reason, ok=excluded.ok,
           delay_ms=excluded.delay_ms, speed_kib=excluded.speed_kib, width=excluded.width,
           height=excluded.height, http_status=excluded.http_status, checked_at=excluded.checked_at,
           next_check_at=excluded.next_check_at, first_fail_at=excluded.first_fail_at,
           rule_hash=excluded.rule_hash, run_id=excluded.run_id, updated_at_ms=excluded.updated_at_ms,
           url=excluded.url, measured_at=excluded.measured_at, cached=excluded.cached,
           source_generation=excluded.source_generation, attempts=excluded.attempts,
           guard_scope=excluded.guard_scope, source_name=excluded.source_name,
           source_group=excluded.source_group, tvg_id=excluded.tvg_id
         WHERE excluded.source_generation > quality_results.source_generation
            OR (excluded.source_generation = quality_results.source_generation
                AND (excluded.measured_at > quality_results.measured_at
                     OR (excluded.measured_at = quality_results.measured_at
                         AND (excluded.checked_at > quality_results.checked_at
                              OR (excluded.checked_at = quality_results.checked_at
                                  AND ({excluded_rank}) >= ({current_rank}))))))"
    )
}

fn meta_set_conn(conn: &rusqlite::Connection, key: &str, value: &str) -> Result<()> {
    conn.execute(
        "INSERT INTO quality_meta (key, value, updated_at_ms) VALUES (?1, ?2, ?3)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at_ms = excluded.updated_at_ms",
        params![key, value, crate::users::model::now_ms()],
    )?;
    Ok(())
}

fn meta_set_tx(tx: &Transaction<'_>, key: &str, value: &str) -> Result<()> {
    tx.execute(
        "INSERT INTO quality_meta (key, value, updated_at_ms) VALUES (?1, ?2, ?3)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at_ms = excluded.updated_at_ms",
        params![key, value, crate::users::model::now_ms()],
    )?;
    Ok(())
}

fn row_to_result(row: &Row<'_>) -> rusqlite::Result<QualityResult> {
    let checked_at: i64 = row.get(17)?;
    Ok(QualityResult {
        key: row.get(0)?,
        scope: row.get(1)?,
        source_id: row.get(2)?,
        source_key: row.get(3)?,
        gid: row.get(4)?,
        cid: row.get(5)?,
        name: row.get(6)?,
        target_group: row.get(7)?,
        url_hash: row.get(8)?,
        action: row.get(9)?,
        reason: row.get(10)?,
        ok: row.get::<_, i64>(11)? != 0,
        delay_ms: row.get::<_, Option<i64>>(12)?.map(|value| value as u32),
        speed_kib: row.get::<_, Option<i64>>(13)?.map(|value| value as u32),
        width: row.get::<_, Option<i64>>(14)?.map(|value| value as u16),
        height: row.get::<_, Option<i64>>(15)?.map(|value| value as u16),
        http_status: row.get::<_, Option<i64>>(16)?.map(|value| value as u16),
        checked_at,
        next_check_at: row.get(18)?,
        first_fail_at: row.get(19)?,
        rule_hash: row.get(20)?,
        run_id: row.get(21)?,
        updated_at_ms: row.get(22)?,
        url: row.get(23)?,
        measured_at: row.get::<_, Option<i64>>(24)?.unwrap_or(checked_at),
        cached: row.get::<_, i64>(25)? != 0,
        source_generation: row.get::<_, i64>(26)? as u64,
        attempts: row.get::<_, i64>(27)? as u32,
        guard_scope: row.get(28)?,
        source_name: row.get(29)?,
        source_group: row.get(30)?,
        tvg_id: row.get(31)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> (QualityStore, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("tvb-quality-{}", uuid::Uuid::new_v4()));
        let conn = crate::db::connect(&dir.join("tvb.db")).expect("db");
        (QualityStore::new(conn), dir)
    }

    fn sample(key: &str, action: &str, checked_at: i64) -> QualityResult {
        QualityResult {
            key: key.into(),
            scope: "sync".into(),
            source_id: "s1".into(),
            source_key: "name:CCTV-5".into(),
            gid: "sports".into(),
            cid: "c5".into(),
            name: "CCTV-5".into(),
            target_group: "体育".into(),
            url_hash: "abc".into(),
            url: "http://up/a.m3u8".into(),
            action: action.into(),
            reason: "pass".into(),
            checked_at,
            measured_at: checked_at,
            guard_scope: "source".into(),
            ..QualityResult::default()
        }
    }

    fn result(
        key: &str,
        generation: u64,
        measured_at: i64,
        checked_at: i64,
        action: &str,
    ) -> QualityResult {
        QualityResult {
            key: key.into(),
            scope: "sync".into(),
            action: action.into(),
            reason: "pass".into(),
            checked_at,
            measured_at,
            source_generation: generation,
            updated_at_ms: checked_at,
            ..Default::default()
        }
    }

    #[test]
    fn url_roundtrips() {
        let (store, dir) = store();
        store
            .upsert(&sample("sync:s1:name:CCTV-5", "admitted", 1))
            .unwrap();
        let item = store.get("sync:s1:name:CCTV-5").unwrap().expect("结果");
        assert_eq!(item.url, "http://up/a.m3u8");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn upsert_updates_same_stable_key() {
        let (store, dir) = store();
        store
            .upsert(&sample("sync:s1:name:CCTV-5", "admitted", 1))
            .unwrap();
        store
            .upsert(&sample("sync:s1:name:CCTV-5", "removed", 2))
            .unwrap();
        let (total, items) = store.list(&QualityFilter::default()).unwrap();
        assert_eq!(total, 1);
        assert_eq!(items[0].action, "removed");
        assert!(store.get("sync:s1:name:CCTV-5").unwrap().is_some());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn older_result_does_not_overwrite_newer() {
        let (store, dir) = store();
        store
            .upsert(&sample("sync:s1:name:CCTV-5", "admitted", 20))
            .unwrap();
        store
            .upsert(&sample("sync:s1:name:CCTV-5", "removed", 10))
            .unwrap();
        let item = store.get("sync:s1:name:CCTV-5").unwrap().expect("结果");
        assert_eq!(item.action, "admitted", "旧结果不得覆盖新结果");
        assert_eq!(item.checked_at, 20);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn cleanup_keeps_admitted_and_recent() {
        let (store, dir) = store();
        let now = 1_000_000;
        store.upsert(&sample("sync:s1:a", "admitted", 1)).unwrap();
        store
            .upsert(&sample("sync:s1:b", "removed", now - 8 * 86_400))
            .unwrap();
        store
            .upsert(&sample("sync:s1:c", "removed", now - 86_400))
            .unwrap();
        assert_eq!(store.cleanup(7, now).unwrap(), 1);
        assert!(
            store.get("sync:s1:a").unwrap().is_some(),
            "admitted 不按保留期删除"
        );
        assert!(store.get("sync:s1:b").unwrap().is_none());
        assert!(store.get("sync:s1:c").unwrap().is_some());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn upsert_orders_by_generation_measured_checked_action() {
        let (store, dir) = store();
        store.upsert(&result("k", 2, 100, 100, "admitted")).unwrap();
        store.upsert(&result("k", 1, 999, 999, "rejected")).unwrap();
        assert_eq!(
            store.get("k").unwrap().unwrap().action,
            "admitted",
            "旧代次不得覆盖"
        );

        store.upsert(&result("k", 2, 150, 150, "rejected")).unwrap();
        assert_eq!(
            store.get("k").unwrap().unwrap().action,
            "rejected",
            "新测量覆盖"
        );

        store.upsert(&result("k", 2, 150, 140, "admitted")).unwrap();
        assert_eq!(
            store.get("k").unwrap().unwrap().action,
            "rejected",
            "旧 checked_at 不得覆盖"
        );

        store.upsert(&result("k", 2, 150, 150, "held")).unwrap();
        assert_eq!(
            store.get("k").unwrap().unwrap().action,
            "rejected",
            "同时间结论类优先于 held"
        );

        store.upsert(&result("k", 2, 150, 150, "removed")).unwrap();
        assert_eq!(
            store.get("k").unwrap().unwrap().action,
            "removed",
            "同时间同优先级后写覆盖"
        );

        store.upsert(&result("k", 2, 150, 160, "held")).unwrap();
        assert_eq!(
            store.get("k").unwrap().unwrap().action,
            "held",
            "较新事件覆盖旧结论"
        );

        store.upsert(&result("k", 2, 150, 160, "rejected")).unwrap();
        assert_eq!(
            store.get("k").unwrap().unwrap().action,
            "rejected",
            "同时间更高优先级覆盖"
        );

        store.upsert(&result("k", 3, 10, 10, "held")).unwrap();
        assert_eq!(
            store.get("k").unwrap().unwrap().action,
            "held",
            "更高代次覆盖"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn upsert_writes_new_result_fields() {
        let (store, dir) = store();
        let mut row = result("k", 3, 50, 60, "admitted");
        row.cached = true;
        row.attempts = 2;
        row.guard_scope = "all".into();
        store.upsert(&row).unwrap();
        let got = store.get("k").unwrap().unwrap();
        assert_eq!(
            (
                got.measured_at,
                got.cached,
                got.source_generation,
                got.attempts,
                got.guard_scope.as_str()
            ),
            (50, true, 3, 2, "all")
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn legacy_null_measured_at_decodes_as_checked_at() {
        let (store, dir) = store();
        store.upsert(&sample("k", "admitted", 77)).unwrap();
        {
            let conn = store.conn.lock().unwrap();
            conn.execute(
                "UPDATE quality_results SET measured_at = NULL WHERE key = 'k'",
                [],
            )
            .unwrap();
        }
        let got = store.get("k").unwrap().unwrap();
        assert_eq!(got.measured_at, 77);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn search_matches_channel_id() {
        let (store, dir) = store();
        store.upsert(&sample("sync:s1:a", "admitted", 1)).unwrap();
        let filter = QualityFilter {
            q: Some("c5".into()),
            ..QualityFilter::default()
        };
        assert_eq!(store.list(&filter).unwrap().0, 1, "搜索应匹配频道 id");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn get_many_reads_across_query_chunks() {
        let (store, dir) = store();
        let keys: Vec<String> = (0..401).map(|index| format!("sync:s1:{index}")).collect();
        for (index, key) in keys.iter().enumerate() {
            let mut item = sample(key, "admitted", index as i64 + 1);
            item.source_key = index.to_string();
            store.upsert(&item).unwrap();
        }
        let rows = store.get_many(&keys).unwrap();
        assert_eq!(rows.len(), 401);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn list_filters_and_meta_roundtrip() {
        let (store, dir) = store();
        store.upsert(&sample("sync:s1:a", "admitted", 1)).unwrap();
        store.upsert(&sample("sync:s1:b", "removed", 2)).unwrap();
        let filter = QualityFilter {
            action: Some("removed".into()),
            ..QualityFilter::default()
        };
        assert_eq!(store.list(&filter).unwrap().0, 1);
        store.meta_set("next_run_at", "123").unwrap();
        assert_eq!(
            store.meta_get("next_run_at").unwrap().as_deref(),
            Some("123")
        );
        let _ = std::fs::remove_dir_all(dir);
    }
}

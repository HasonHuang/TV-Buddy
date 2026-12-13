//! 数据库：单文件 SQLite 存储。
//!
//! 一个库文件装配置、用户、令牌与指标历史。运行时只用这一个文件。
//! 建表是幂等的，启动时执行一次。
//! 连接设 WAL 与 `synchronous = NORMAL`，进程内共用一条。

use std::{
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::{Context, Result};
use rusqlite::{Connection, ErrorCode};

/// 进程内共用的数据库连接。
///
/// 写入串行化。本项目写入量小，一条连接足够，且事务边界清楚。
pub type SharedConn = Arc<Mutex<Connection>>;

/// 配置文档在 `settings` 表里的键。
pub const CONFIG_KEY: &str = "config";

/// 打开或创建数据库，并建表。
pub fn connect(path: &Path) -> Result<SharedConn> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("创建目录失败: {}", parent.display()))?;
        }
    }
    let conn = Connection::open(path)
        .map_err(|error| {
            let permission = is_open_permission_error(&error);
            let error = anyhow::Error::new(error);
            if permission {
                error.context(open_permission_hint(path))
            } else {
                error
            }
        })
        .with_context(|| format!("打开数据库失败: {}", path.display()))?;
    conn.pragma_update(None, "journal_mode", "WAL").ok();
    conn.pragma_update(None, "synchronous", "NORMAL").ok();
    // 管理 CLI 与服务可能同时写。等待而不是立刻报错。
    conn.busy_timeout(Duration::from_millis(5000)).ok();
    // WAL 长期运行会膨胀。限制单个 WAL 文件。
    conn.pragma_update(None, "journal_size_limit", 4 * 1024 * 1024)
        .ok();
    init_schema(&conn)?;
    restrict_permissions(path);
    Ok(Arc::new(Mutex::new(conn)))
}

/// 判断 SQLite 错误是否由权限或路径引起。
fn is_open_permission_error(error: &rusqlite::Error) -> bool {
    matches!(
        error.sqlite_error_code(),
        Some(ErrorCode::CannotOpen | ErrorCode::PermissionDenied | ErrorCode::ReadOnly)
    )
}

/// 生成数据库打不开时的修复提示。
///
/// 该提示作为 cause 写入错误链。最外层文案仍是 `打开数据库失败: <path>`。
fn open_permission_hint(path: &Path) -> String {
    let dir = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    format!(
        "提示：数据库目录不可写。\n\
         要修复，在宿主机执行 sudo chown -R 10001:10001 <宿主目录>。\n\
         如果 compose 文件设置了 user:，改用对应的 UID:GID。\n\
         宿主机不需要创建该用户。\n\
         非 Docker 部署：检查目录属主与写权限。\n\
         目录：{}",
        dir.display()
    )
}

/// 库文件只给属主读写。里面存口令散列与访问令牌。
fn restrict_permissions(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    let _ = path;
}

/// 建表。三张表都用同一套 JSON 文档结构。
fn init_schema(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS settings (
             key TEXT PRIMARY KEY NOT NULL,
             value TEXT NOT NULL,
             updated_at_ms BIGINT NOT NULL
         );
         CREATE TABLE IF NOT EXISTS users (
             id TEXT PRIMARY KEY NOT NULL,
             sort_order BIGINT NOT NULL,
             config_json TEXT NOT NULL,
             updated_at_ms BIGINT NOT NULL
         );
         CREATE INDEX IF NOT EXISTS users_order_idx ON users (sort_order, id);
         CREATE TABLE IF NOT EXISTS access_tokens (
             id TEXT PRIMARY KEY NOT NULL,
             sort_order BIGINT NOT NULL,
             config_json TEXT NOT NULL,
             updated_at_ms BIGINT NOT NULL
         );
         CREATE INDEX IF NOT EXISTS access_tokens_order_idx
             ON access_tokens (sort_order, id);
         CREATE TABLE IF NOT EXISTS epg_sources (
             id TEXT PRIMARY KEY NOT NULL,
             sort_order BIGINT NOT NULL,
             config_json TEXT NOT NULL,
             updated_at_ms BIGINT NOT NULL
         );
         CREATE INDEX IF NOT EXISTS epg_sources_order_idx
             ON epg_sources (sort_order, id);
         CREATE TABLE IF NOT EXISTS epg_bindings (
             id TEXT PRIMARY KEY NOT NULL,
             sort_order BIGINT NOT NULL,
             config_json TEXT NOT NULL,
             updated_at_ms BIGINT NOT NULL
         );
         CREATE INDEX IF NOT EXISTS epg_bindings_order_idx
             ON epg_bindings (sort_order, id);
         CREATE TABLE IF NOT EXISTS epg_rules (
             id TEXT PRIMARY KEY NOT NULL,
             sort_order BIGINT NOT NULL,
             config_json TEXT NOT NULL,
             updated_at_ms BIGINT NOT NULL
         );
         CREATE INDEX IF NOT EXISTS epg_rules_order_idx
             ON epg_rules (sort_order, id);
         CREATE TABLE IF NOT EXISTS quality_results (
             key TEXT PRIMARY KEY NOT NULL,
             scope TEXT NOT NULL,
             source_id TEXT NOT NULL DEFAULT '',
             source_key TEXT NOT NULL DEFAULT '',
             gid TEXT NOT NULL DEFAULT '',
             cid TEXT NOT NULL DEFAULT '',
             name TEXT NOT NULL DEFAULT '',
             target_group TEXT NOT NULL DEFAULT '',
             url_hash TEXT NOT NULL DEFAULT '',
             action TEXT NOT NULL,
             reason TEXT NOT NULL,
             ok INTEGER NOT NULL DEFAULT 0,
             delay_ms INTEGER,
             speed_kib INTEGER,
             width INTEGER,
             height INTEGER,
             http_status INTEGER,
             checked_at INTEGER NOT NULL,
             next_check_at INTEGER NOT NULL DEFAULT 0,
             first_fail_at INTEGER,
             rule_hash TEXT NOT NULL DEFAULT '',
             run_id TEXT NOT NULL DEFAULT '',
             updated_at_ms BIGINT NOT NULL,
             url TEXT NOT NULL DEFAULT ''
         );
         CREATE INDEX IF NOT EXISTS quality_results_checked_idx
             ON quality_results (checked_at);
         CREATE INDEX IF NOT EXISTS quality_results_source_idx
             ON quality_results (source_id, checked_at);
         CREATE INDEX IF NOT EXISTS quality_results_action_idx
             ON quality_results (action, checked_at);
         CREATE TABLE IF NOT EXISTS quality_meta (
             key TEXT PRIMARY KEY NOT NULL,
             value TEXT NOT NULL,
             updated_at_ms BIGINT NOT NULL
         );",
    )
    .context("建表失败")?;
    // 旧库补列。已有该列时跳过。
    ensure_column(conn, "quality_results", "url", "TEXT NOT NULL DEFAULT ''")?;
    Ok(())
}

/// 给旧表补一列。列已存在时不报错。
fn ensure_column(conn: &Connection, table: &str, column: &str, decl: &str) -> Result<()> {
    let mut statement = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let exists = statement
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<rusqlite::Result<Vec<_>>>()?
        .iter()
        .any(|name| name == column);
    drop(statement);
    if !exists {
        conn.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN {column} {decl}"))
            .with_context(|| format!("补列失败: {table}.{column}"))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir() -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("tv-buddy-db-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("建临时目录");
        dir
    }

    fn chain_messages(error: &anyhow::Error) -> Vec<String> {
        error.chain().map(ToString::to_string).collect()
    }

    #[test]
    fn cannot_open_is_permission_error() {
        let error = rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CANTOPEN),
            Some("unable to open database file".to_string()),
        );
        assert!(is_open_permission_error(&error));
    }

    #[cfg(unix)]
    #[test]
    fn directory_path_keeps_context_and_adds_hint() {
        let dir = temp_dir();
        let error = match connect(&dir) {
            Ok(_) => panic!("目录不能作为数据库路径"),
            Err(error) => error,
        };
        let messages = chain_messages(&error);
        assert_eq!(messages[0], format!("打开数据库失败: {}", dir.display()));
        assert!(messages
            .iter()
            .any(|message| message.contains("sudo chown -R 10001:10001 <宿主目录>")));
        assert!(messages
            .iter()
            .any(|message| message.contains("非 Docker 部署")));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[cfg(unix)]
    #[test]
    fn unwritable_directory_keeps_context_and_adds_hint() {
        use std::os::unix::fs::PermissionsExt;

        let dir = temp_dir();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o500))
            .expect("去掉目录写权限");
        let path = dir.join("tv-buddy.db");
        let error = match connect(&path) {
            // root 不受目录权限限制。跳过，避免误报。
            Ok(_) => {
                std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).ok();
                std::fs::remove_dir_all(&dir).ok();
                return;
            }
            Err(error) => error,
        };
        let messages = chain_messages(&error);
        assert_eq!(messages[0], format!("打开数据库失败: {}", path.display()));
        assert!(messages
            .iter()
            .any(|message| message.contains("sudo chown -R 10001:10001 <宿主目录>")));
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).ok();
        std::fs::remove_dir_all(&dir).ok();
    }
}

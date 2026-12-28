//! CLI storage 路径的 SQLite schema 初始化和连接管理。
//!
//! 这里复用库层 schema.sql；索引写入由库层 CodeGraph 负责。

use std::fs;
use std::path::{Path, PathBuf};

use rusqlite::{Connection, OptionalExtension};
use rustcodegraph::DatabaseConnection;
use rustcodegraph::directory::get_code_graph_dir;

use super::super::args::CLI_NAME;

pub(crate) fn database_path(project_root: &Path) -> PathBuf {
    // 数据库始终放在项目本地 .rustcodegraph 下，避免不同 workspace 共享状态。
    get_code_graph_dir(project_root).join("rustcodegraph.db")
}

fn ensure_rustcodegraph_dir(project_root: &Path) -> Result<(), String> {
    // .gitignore 随目录创建，防止本地索引文件被误提交。
    let dir = get_code_graph_dir(project_root);
    fs::create_dir_all(&dir).map_err(|err| format!("failed to create {}: {err}", dir.display()))?;
    let gitignore = dir.join(".gitignore");
    if !gitignore.exists() {
        fs::write(
            &gitignore,
            "# RustCodeGraph data files - local to each machine, not for committing.\n*\n!.gitignore\n",
        )
        .map_err(|err| format!("failed to write {}: {err}", gitignore.display()))?;
    }
    Ok(())
}

pub(crate) fn initialize_sqlite_database(project_root: &Path) -> Result<(), String> {
    ensure_rustcodegraph_dir(project_root)?;
    let path = database_path(project_root);
    // Empty files can be initialized in place. Never unlink a database on a
    // failed schema probe: another process may be holding an exclusive lock.
    DatabaseConnection::initialize(&path)
        .and_then(|mut db| db.close())
        .map_err(|err| format!("failed to initialize {}: {err}", path.display()))
}

pub(crate) fn open_sqlite_database(project_root: &Path) -> Result<Connection, String> {
    let path = database_path(project_root);
    if !path.exists() {
        return Err(format!(
            "RustCodeGraph not initialized in {}. Run \"{CLI_NAME} init -i\" first.",
            project_root.display()
        ));
    }
    let conn = Connection::open(&path)
        .map_err(|err| format!("failed to open {}: {err}", path.display()))?;
    configure_sqlite(&conn)?;
    if !connection_has_schema(&conn)? {
        return Err(format!(
            "RustCodeGraph database at {} is missing schema. Run \"{CLI_NAME} init\" again.",
            path.display()
        ));
    }
    Ok(conn)
}

fn configure_sqlite(conn: &Connection) -> Result<(), String> {
    // WAL + busy_timeout 让 watcher/MCP/CLI 短时间并发读写时更不容易互相打断。
    conn.execute_batch(
        r#"
        PRAGMA busy_timeout = 5000;
        PRAGMA foreign_keys = ON;
        PRAGMA journal_mode = WAL;
        PRAGMA synchronous = NORMAL;
        "#,
    )
    .map_err(|err| format!("failed to configure SQLite: {err}"))
}

fn connection_has_schema(conn: &Connection) -> Result<bool, String> {
    conn.query_row(
        "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'nodes' LIMIT 1",
        [],
        |_| Ok(()),
    )
    .optional()
    .map(|row| row.is_some())
    .map_err(|err| format!("failed to inspect RustCodeGraph database: {err}"))
}

pub(crate) fn check_sqlite_initialized(project_root: &Path) -> Result<bool, String> {
    let path = database_path(project_root);
    if !path
        .try_exists()
        .map_err(|err| format!("failed to check {}: {err}", path.display()))?
    {
        return Ok(false);
    }
    let conn = Connection::open_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|err| format!("failed to inspect {}: {err}", path.display()))?;
    connection_has_schema(&conn)
}

pub(crate) fn is_sqlite_initialized(project_root: &Path) -> bool {
    check_sqlite_initialized(project_root).unwrap_or(false)
}

//! CLI command 模块使用的 SQLite storage facade。
//!
//! 子模块负责 JSON 转换、查询、源码读取、初始化和统计；这里集中 re-export 让
//! CLI/MCP handler 不需要知道表结构细节。

mod json_helpers;
mod query;
mod source;
mod sqlite;
mod stats;

use std::collections::BTreeMap;

use rustcodegraph::types::LineNumber;
use serde::Serialize;

pub(crate) use query::affected_files_for_changes;
pub(crate) use source::{is_test_file, normalize_index_path};
pub(crate) use sqlite::{
    check_sqlite_initialized, database_path, initialize_sqlite_database, is_sqlite_initialized,
    open_sqlite_database,
};
pub(crate) use stats::{
    format_mcp_status, read_last_indexed_at, read_sqlite_stats, unix_ms_to_iso,
};

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SqliteStats {
    pub(crate) node_count: u64,
    pub(crate) edge_count: u64,
    pub(crate) file_count: u64,
    pub(crate) nodes_by_kind: BTreeMap<String, u64>,
    pub(crate) files_by_language: BTreeMap<String, u64>,
    pub(crate) last_updated: rustcodegraph::types::TimestampMs,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct QueryMatch {
    // 这是 CLI 查询输出的轻量视图，不包含完整 Node 字段，减少 SQLite row mapping 成本。
    pub(crate) id: String,
    pub(crate) kind: rustcodegraph::NodeKind,
    pub(crate) name: String,
    pub(crate) qualified_name: String,
    pub(crate) file_path: String,
    pub(crate) start_line: LineNumber,
    pub(crate) signature: Option<String>,
}

impl From<rustcodegraph::Node> for QueryMatch {
    fn from(node: rustcodegraph::Node) -> Self {
        Self {
            id: node.id,
            kind: node.kind,
            name: node.name,
            qualified_name: node.qualified_name,
            file_path: node.file_path,
            start_line: node.start_line,
            signature: node.signature,
        }
    }
}

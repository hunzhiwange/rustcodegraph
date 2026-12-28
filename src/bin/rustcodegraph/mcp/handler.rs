//! CLI stdio server 的 JSON-RPC/MCP 请求处理。
//!
//! 这个 handler 有意保持“失败尽量成功形态”：未索引、缺少 roots 等可恢复情况
//! 返回工具文本而不是 JSON-RPC 错误，避免宿主 agent 因早期错误放弃 rustcodegraph。

use std::io::{BufRead, Write};
use std::path::Path;

use rustcodegraph::mcp::server_instructions::{SERVER_INSTRUCTIONS, SERVER_INSTRUCTIONS_UNINDEXED};
use rustcodegraph::mcp::session::first_root_path;
use serde_json::{Value, json};

use super::session::McpStdioSession;
use super::wire::{McpWireFormat, read_mcp_wire_message, write_mcp_wire_message};
use crate::rustcodegraph_cli::args::resolve_project_path;
use crate::rustcodegraph_cli::storage::{
    format_mcp_status, open_sqlite_database, read_sqlite_stats,
};
use rustcodegraph::mcp::tools::{get_static_tools, is_tool_allowed, tools};

pub(crate) fn handle_mcp_message<R: BufRead, W: Write>(
    session: &mut McpStdioSession,
    reader: &mut R,
    writer: &mut W,
    message: Value,
    wire: McpWireFormat,
) -> Result<(), String> {
    // Notification 没有 id，按 JSON-RPC 规范不需要响应；这包括 initialized 等消息。
    let id = message.get("id").cloned();
    let method = message.get("method").and_then(Value::as_str).unwrap_or("");
    let Some(id) = id else {
        return Ok(());
    };

    if let Some(reply) = configured_tool_reply(&message) {
        return write_mcp_wire_message(writer, &reply, wire);
    }
    let mut deferred = Vec::new();
    let response = match method {
        "initialize" => {
            session.capture_initialize_params(message.get("params"));
            let initialized = super::session::default_project_active(&session.project_root);
            mcp_success(
                id,
                json!({
                    "protocolVersion": "2024-11-05",
                    "capabilities": { "tools": {} },
                    "serverInfo": {
                        "name": "rustcodegraph",
                        "version": env!("CARGO_PKG_VERSION"),
                    },
                    "instructions": if initialized { SERVER_INSTRUCTIONS } else { SERVER_INSTRUCTIONS_UNINDEXED },
                }),
            )
        }
        "tools/list" => {
            return write_mcp_wire_message(
                writer,
                &mcp_success(id, json!({ "tools": tools() })),
                wire,
            );
        }
        "resources/list" => mcp_success(id, json!({ "resources": [] })),
        "prompts/list" => mcp_success(id, json!({ "prompts": [] })),
        "tools/call" => {
            let params = message.get("params").cloned().unwrap_or_else(|| json!({}));
            let name = params
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let mut arguments = params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            let short = name.strip_prefix("rustcodegraph_").unwrap_or(&name);
            let canonical = match short {
                "query" => "rustcodegraph_search".to_owned(),
                other => format!("rustcodegraph_{other}"),
            };
            // In the files tool, path selects a directory inside the project.
            // Keep the legacy path alias for project selection on other tools.
            let explicit = arguments
                .get("projectPath")
                .and_then(Value::as_str)
                .or_else(|| {
                    if short == "files" {
                        None
                    } else {
                        arguments.get("path").and_then(Value::as_str)
                    }
                })
                .map(str::to_owned);
            if explicit.is_none() && !super::session::default_project_active(&session.project_root)
            {
                maybe_resolve_project_from_client_roots(
                    session,
                    reader,
                    writer,
                    wire,
                    &mut deferred,
                )?;
            }
            let root = explicit
                .map(|path| resolve_project_path(Some(path)))
                .unwrap_or_else(|| session.project_root.clone());
            let result = if !super::session::default_project_active(&root) {
                mcp_tool_result(not_indexed_mcp_message(&root), false)
            } else if short == "status" {
                match open_sqlite_database(&root).and_then(|conn| read_sqlite_stats(&conn)) {
                    Ok(stats) => mcp_tool_result(
                        with_mcp_index_state_notice(format_mcp_status(&stats), &root),
                        false,
                    ),
                    Err(err) => mcp_tool_result(err, true),
                }
            } else {
                session.catch_up_once(&root);
                let mut args = arguments
                    .as_object_mut()
                    .map(std::mem::take)
                    .unwrap_or_default();
                args.insert("projectPath".into(), json!(root.to_string_lossy()));
                let alias = match short {
                    "search" | "query" | "explore" => Some(("search", "query")),
                    "node" | "callers" | "callees" | "impact" => Some(("name", "symbol")),
                    "files" => Some(("filter", "path")),
                    _ => None,
                };
                if let Some((from, to)) = alias
                    && !args.contains_key(to)
                    && let Some(value) = args.remove(from)
                {
                    args.insert(to.to_owned(), value);
                }
                for key in ["limit", "depth", "offset", "line", "maxFiles", "maxDepth"] {
                    if let Some(value) = args
                        .get(key)
                        .and_then(Value::as_str)
                        .and_then(|s| s.parse::<u64>().ok())
                    {
                        args.insert(key.to_string(), json!(value));
                    }
                }
                serde_json::to_value(session.tool_handler.execute_in_session(
                    &canonical,
                    &args,
                    &mut session.explore_state,
                ))
                .map_err(|error| error.to_string())?
            };
            mcp_success(id, result)
        }
        "ping" | "shutdown" => mcp_success(id, json!({})),
        _ => mcp_error(id, -32601, &format!("Method not found: {method}")),
    };

    write_mcp_wire_message(writer, &response, wire)?;
    // The session attempts roots negotiation only once. Dispatch requests
    // that arrived during negotiation with the now resolved project.
    for pending in deferred {
        handle_mcp_message(session, reader, writer, pending.value, pending.wire)?;
    }
    if matches!(method, "initialize" | "tools/call") {
        session.start_watcher();
        if method == "initialize" && !session.watch_enabled {
            eprintln!("[RustCodeGraph MCP] File watcher disabled by --no-watch");
        }
    }
    Ok(())
}

fn maybe_resolve_project_from_client_roots<R: BufRead, W: Write>(
    session: &mut McpStdioSession,
    reader: &mut R,
    writer: &mut W,
    wire: McpWireFormat,
    deferred: &mut Vec<super::wire::McpWireMessage>,
) -> Result<(), String> {
    if session.roots_attempted || !session.client_supports_roots {
        return Ok(());
    }
    session.roots_attempted = true;

    // 有些 host 初始化时不给 rootUri，但支持 server-initiated roots/list；
    // 只在第一次需要解析默认项目的工具调用上尝试。
    let request_id = session.next_roots_request_id();
    let request_id_value = Value::String(request_id.clone());
    write_mcp_wire_message(
        writer,
        &json!({
            "jsonrpc": "2.0",
            "id": request_id,
            "method": "roots/list",
        }),
        wire,
    )?;

    while let Some(message) = read_mcp_wire_message(reader)? {
        if let Some(method) = message.value.get("method").and_then(Value::as_str) {
            if matches!(
                method,
                "ping" | "tools/list" | "resources/list" | "prompts/list"
            ) {
                handle_mcp_message(session, reader, writer, message.value, message.wire)?;
            } else if message.value.get("id").is_some() {
                deferred.push(message);
            }
            continue;
        }
        if message.value.get("id") != Some(&request_id_value) {
            continue;
        }
        if let Some(root) = message.value.get("result").and_then(first_root_path) {
            session.project_root = resolve_project_path(Some(root.to_string_lossy().into_owned()));
        }
        return Ok(());
    }

    Ok(())
}

fn not_indexed_mcp_message(searched: &Path) -> String {
    format!(
        "No RustCodeGraph project is loaded for this session.\nSearched for a .rustcodegraph/ directory starting from: {}\nTo use an indexed project, pass projectPath or set --path in the MCP server config. To index this project, run rustcodegraph init -i in the project root; indexing is the user's decision.",
        searched.display()
    )
}

fn mcp_success(id: Value, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

fn mcp_error(id: Value, code: i64, message: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": { "code": code, "message": message }
    })
}

fn mcp_tool_result(text: String, is_error: bool) -> Value {
    json!({
        "content": [{ "type": "text", "text": text }],
        "isError": is_error
    })
}

/// The proxy has the client's environment. Answer its configured tool
/// list and disabled calls there before project resolution or catch-up.
/// Direct stdio uses the same check, including for status and query aliases.
pub(crate) fn configured_tool_reply(message: &Value) -> Option<Value> {
    let id = message.get("id")?;
    match message.get("method")?.as_str()? {
        "tools/list"
            if std::env::var("RUSTCODEGRAPH_MCP_TOOLS")
                .is_ok_and(|value| !value.trim().is_empty()) =>
        {
            Some(mcp_success(
                id.clone(),
                json!({ "tools": get_static_tools() }),
            ))
        }
        "tools/call" => {
            let name = message
                .pointer("/params/name")
                .and_then(Value::as_str)
                .unwrap_or_default();
            (!is_tool_allowed(name)).then(|| {
                mcp_success(
                    id.clone(),
                    mcp_tool_result(
                        format!("Tool {name} is disabled via RUSTCODEGRAPH_MCP_TOOLS"),
                        true,
                    ),
                )
            })
        }
        _ => None,
    }
}

fn with_mcp_index_state_notice(text: String, project_root: &Path) -> String {
    // 工具结果前置 stale/degraded 提醒，但保持 isError=false；这是“内容可能旧”的提示，
    // 不是协议或工具执行失败。
    let Ok(mut cg) = rustcodegraph::CodeGraph::open_sync(project_root) else {
        return text;
    };
    let degraded = cg.get_watcher_degraded_reason();
    let pending = cg.get_pending_files();
    cg.close();

    if let Some(reason) = degraded {
        return format!(
            "⚠️ RustCodeGraph auto-sync is DISABLED - live file watching stopped, so this index may be stale.\n  Reason: {reason}\n\n{text}"
        );
    }
    if pending.is_empty() {
        return text;
    }
    let files = pending
        .iter()
        .take(10)
        .map(|pending| format!("  - {}", pending.path))
        .collect::<Vec<_>>()
        .join("\n");
    let more = pending.len().saturating_sub(10);
    let suffix = if more > 0 {
        format!("\n  - ...and {more} more")
    } else {
        String::new()
    };
    format!(
        "⚠️ Some files were edited since the last index sync and may be stale in this response:\n{files}{suffix}\nThese files are waiting for the next batch sync; the watcher will refresh the graph automatically. Treat only those entries as possibly stale until that batch sync completes.\n\n{text}"
    )
}

//! Shared helpers for MCP tool implementations.
//!
//! 这些函数保持工具输出的一致排序、路径匹配和标签映射。它们不访问 MCP transport，
//! 只处理 CodeGraph 查询结果到面向 agent 的文本之间的细节。

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use crate::types::{EdgeKind, Language, Node, NodeKind};

pub(super) fn find_symbol_matches(cg: &mut crate::CodeGraph, symbol: &str) -> Vec<Node> {
    let symbol = symbol.trim();
    if symbol.is_empty() {
        return Vec::new();
    }
    let is_qualified = symbol.contains('.') || symbol.contains('/') || symbol.contains("::");
    if !is_qualified {
        // 普通短名先拿所有精确定义，让 node/graph_query 能一次展示 overload；
        // 只有没有精确命中时才退到 FTS 的首个候选。
        let mut exact = cg.get_nodes_by_name(symbol);
        if !exact.is_empty() {
            sort_nodes_for_output(&mut exact);
            return exact;
        }
        return cg
            .search_nodes(symbol, None)
            .into_iter()
            .next()
            .map(|result| vec![result.node])
            .unwrap_or_default();
    }

    // Scope filtering must happen before a ranked-search limit can discard
    // the intended overload. Look up every exact tail first.
    let mut matches = last_qualifier_part(symbol)
        .map(|tail| cg.get_nodes_by_name(tail))
        .unwrap_or_default();
    matches.retain(|node| node_matches_symbol(node, symbol));
    if matches.is_empty() {
        matches = cg
            .search_nodes(symbol, None)
            .into_iter()
            .map(|hit| hit.node)
            .filter(|node| node_matches_symbol(node, symbol))
            .collect();
    }
    sort_nodes_for_output(&mut matches);
    matches
}

pub(super) fn edge_kind_label(kind: EdgeKind) -> &'static str {
    match kind {
        EdgeKind::Contains => "contains",
        EdgeKind::Calls => "calls",
        EdgeKind::Imports => "imports",
        EdgeKind::Exports => "exports",
        EdgeKind::Extends => "extends",
        EdgeKind::Implements => "implements",
        EdgeKind::References => "references",
        EdgeKind::TypeOf => "type_of",
        EdgeKind::Returns => "returns",
        EdgeKind::Instantiates => "instantiates",
        EdgeKind::Overrides => "overrides",
        EdgeKind::Decorates => "decorates",
    }
}

// Prefer an exact project-relative path. Suffix hints must start at a
// component boundary: auth.ts must never select oauth.ts.
pub(super) fn narrow_to_file(nodes: &mut Vec<Node>, root: &str, hint: &str) {
    let normalized = normalize_slashes(hint);
    let relative = Path::new(&normalized)
        .strip_prefix(root)
        .ok()
        .map(|p| normalize_slashes(&p.to_string_lossy()))
        .unwrap_or(normalized);
    let hint = relative.trim_start_matches("./");
    let exact = nodes.iter().any(|node| node.file_path == hint);
    let suffix = format!("/{hint}");
    nodes.retain(|node| node.file_path == hint || (!exact && node.file_path.ends_with(&suffix)));
}

pub(super) fn sort_node_edge_rows(rows: &mut [(Node, crate::types::Edge)]) {
    rows.sort_by(|(a, _), (b, _)| {
        a.file_path
            .cmp(&b.file_path)
            .then_with(|| a.start_line.cmp(&b.start_line))
            .then_with(|| a.name.cmp(&b.name))
    });
}

pub(super) fn dedupe_node_edge_rows(rows: &mut Vec<(Node, crate::types::Edge)>) {
    let mut seen = HashSet::new();
    rows.retain(|(node, _)| seen.insert(node.id.clone()));
}

pub(super) fn sort_nodes_for_output(nodes: &mut [Node]) {
    nodes.sort_by(|a, b| {
        a.file_path
            .cmp(&b.file_path)
            .then_with(|| a.start_line.cmp(&b.start_line))
            .then_with(|| a.name.cmp(&b.name))
    });
}

pub(super) fn dedupe_nodes(nodes: &mut Vec<Node>) {
    let mut seen = HashSet::new();
    nodes.retain(|node| seen.insert(node.id.clone()));
}

pub(super) fn last_qualifier_part(symbol: &str) -> Option<&str> {
    symbol.rsplit(['.', '/', ':']).find(|part| !part.is_empty())
}

pub(super) fn node_matches_symbol(node: &Node, symbol: &str) -> bool {
    if node.name == symbol || node.qualified_name == symbol {
        return true;
    }
    let normalized_symbol = symbol.replace("::", ".").replace('/', ".");
    let normalized_qualified = node.qualified_name.replace("::", ".").replace('/', ".");
    let name = normalized_qualified.to_ascii_lowercase();
    let symbol = normalized_symbol.to_ascii_lowercase();
    name == symbol
        || name
            .strip_suffix(&symbol)
            .is_some_and(|prefix| prefix.ends_with('.'))
}

pub(super) fn language_label(language: Language) -> String {
    serde_json::to_value(language)
        .ok()
        .and_then(|value| value.as_str().map(str::to_owned))
        .unwrap_or_else(|| "unknown".to_string())
}

pub(super) fn project_file_path(project_root: &Path, file_path: &str) -> PathBuf {
    // DB 中通常是项目相对路径；少数调用者会传绝对路径，避免重复 join。
    let path = Path::new(file_path);
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        project_root.join(path)
    }
}

pub(super) fn config_keys(source: &str) -> Vec<String> {
    // MCP 输出配置文件时只暴露 key，不暴露 value，避免把密钥/连接串带进上下文。
    let mut keys = Vec::new();
    let mut seen = HashSet::new();
    for line in source.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with('!') {
            continue;
        }
        let key = trimmed
            .split_once('=')
            .map(|(key, _)| key)
            .or_else(|| trimmed.split_once(':').map(|(key, _)| key))
            .unwrap_or(trimmed)
            .trim();
        if key.is_empty() || key.starts_with('-') {
            continue;
        }
        if seen.insert(key.to_string()) {
            keys.push(key.to_string());
        }
    }
    keys
}

pub(super) fn normalize_slashes(path: &str) -> String {
    path.replace('\\', "/")
}

pub(super) fn node_kind_filter(raw: &str) -> Option<NodeKind> {
    if raw == "type" {
        return Some(NodeKind::TypeAlias);
    }
    serde_json::from_value(serde_json::Value::String(raw.to_owned())).ok()
}

pub(super) fn node_kind_label(kind: NodeKind) -> &'static str {
    match kind {
        NodeKind::File => "file",
        NodeKind::Module => "module",
        NodeKind::Class => "class",
        NodeKind::Struct => "struct",
        NodeKind::Interface => "interface",
        NodeKind::Trait => "trait",
        NodeKind::Protocol => "protocol",
        NodeKind::Function => "function",
        NodeKind::Method => "method",
        NodeKind::Property => "property",
        NodeKind::Field => "field",
        NodeKind::Variable => "variable",
        NodeKind::Constant => "constant",
        NodeKind::Enum => "enum",
        NodeKind::EnumMember => "enum_member",
        NodeKind::TypeAlias => "type_alias",
        NodeKind::Namespace => "namespace",
        NodeKind::Parameter => "parameter",
        NodeKind::Import => "import",
        NodeKind::Export => "export",
        NodeKind::Route => "route",
        NodeKind::Component => "component",
    }
}

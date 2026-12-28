//! CLI query 与 MCP node/explore 输出使用的源码文件辅助。
//!
//! 索引里存相对路径；这里负责把用户输入路径规范化、读取磁盘源码，并生成带行号的
//! 小片段，方便 agent 把返回内容当作已读上下文使用。

use std::path::{Path, PathBuf};

pub(crate) fn normalize_index_path(file_path: &str, project_root: &Path) -> String {
    // 接受 Windows 分隔符、项目绝对路径和相对路径，最终折叠成索引表里的 slash path。
    let mut normalized = file_path.trim().replace('\\', "/");
    if normalized.is_empty() {
        return String::new();
    }

    let root = normalize_slashes(&project_root.to_string_lossy());
    let root = root.trim_end_matches('/');
    if normalized == root {
        normalized.clear();
    } else if let Some(rest) = normalized.strip_prefix(&format!("{root}/")) {
        normalized = rest.to_owned();
    } else {
        let path = PathBuf::from(&normalized);
        if path.is_absolute()
            && let Ok(relative) = path.strip_prefix(project_root)
        {
            normalized = normalize_slashes(&relative.to_string_lossy());
        }
    }

    collapse_slash_path(&normalized)
}

fn collapse_slash_path(path: &str) -> String {
    // 对相对路径保留前导 ..，但绝对路径中的 .. 会向上折叠，匹配 Path::components 的常见语义。
    let absolute = path.starts_with('/');
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." if !absolute && parts.last().is_none_or(|last| *last == "..") => {
                parts.push(part);
            }
            ".." => {
                let _ = parts.pop();
            }
            _ => parts.push(part),
        }
    }
    let collapsed = parts.join("/");
    if absolute && !collapsed.is_empty() {
        format!("/{collapsed}")
    } else {
        collapsed
    }
}

pub(crate) fn is_test_file(path: &str) -> bool {
    // 这是 CLI affected 的粗粒度测试识别，不尝试读取 package/pytest/cargo 配置。
    let lower = path.to_ascii_lowercase();
    lower.starts_with("tests/")
        || lower.starts_with("test/")
        || lower.contains("__tests__/")
        || lower.contains("/tests/")
        || lower.contains("/test/")
        || lower.contains(".test.")
        || lower.contains(".spec.")
        || lower.ends_with("_test.rs")
        || lower.ends_with("_test.go")
        || lower
            .rsplit('/')
            .next()
            .is_some_and(|file| file.starts_with("test_") && file.ends_with(".py"))
        || lower.ends_with("_test.py")
        || lower.ends_with("/test.py")
        || lower == "test.py"
}

pub(crate) fn normalize_slashes(path: &str) -> String {
    path.replace('\\', "/")
}

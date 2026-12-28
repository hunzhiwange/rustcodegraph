//! CLI 参数与路径解析 helpers。
//!
//! 这里仍是轻量手写解析：installer/npm 启动路径需要保持依赖少、启动快，
//! 所以只集中维护 rustcodegraph 子命令实际用到的选项形状。

use std::path::{Path, PathBuf};

use rustcodegraph::directory::unsafe_index_root_reason;

use super::indexer::IndexSummary;
use super::storage::is_sqlite_initialized;

pub(crate) const CLI_NAME: &str = "rustcodegraph";

pub(crate) fn print_index_summary(summary: &IndexSummary) {
    println!(
        "Indexed {} files, skipped {}, created {} nodes and {} edges in {}ms",
        summary.files_indexed,
        summary.files_skipped,
        summary.nodes_created,
        summary.edges_created,
        summary.duration_ms
    );
}

pub(crate) fn print_sync_summary(result: &rustcodegraph::SyncResult) {
    let changed = result.files_added + result.files_modified + result.files_removed;
    println!(
        "Synced {} changed file(s): {} added, {} modified, {} removed in {}ms",
        changed,
        result.files_added,
        result.files_modified,
        result.files_removed,
        result.duration_ms
    );
}

pub(crate) fn guard_safe_root(project_root: &Path, args: &[String]) -> Result<(), String> {
    if has_flag(args, "-f", "--force") {
        return Ok(());
    }
    // 防止误把 home、磁盘根等大目录索引进 .rustcodegraph；强制模式只给显式用户操作。
    if let Some(reason) = unsafe_index_root_reason(project_root) {
        return Err(format!(
            "Refusing to index {} because it looks like {reason}. Pass --force to override.",
            project_root.display()
        ));
    }
    Ok(())
}

pub(crate) fn command_path_arg(args: &[String]) -> Option<String> {
    positional_args(args).into_iter().nth(1)
}

/// Project commands have exactly one optional path. Never let a malformed
/// explicit target fall back to the working directory or its nearest index.
pub(crate) fn project_path_arg(args: &[String]) -> Result<Option<String>, String> {
    let mut positional = positional_args(args).into_iter().skip(1);
    let mut path = positional.next();
    if positional.next().is_some() {
        return Err("Specify only one project path".into());
    }
    for (i, arg) in args.iter().enumerate() {
        let value = match arg.as_str() {
            "-p" | "--path" => args
                .get(i + 1)
                .filter(|v| !v.starts_with('-'))
                .map(String::as_str)
                .ok_or("Missing project path after -p/--path")?,
            _ => match arg
                .strip_prefix("-p=")
                .or_else(|| arg.strip_prefix("--path="))
            {
                Some(value) => value,
                None => continue,
            },
        };
        if path.replace(value.to_owned()).is_some() {
            return Err("Specify only one project path".into());
        }
    }
    if path.as_deref().is_some_and(|s| s.trim().is_empty()) {
        return Err("Project path cannot be empty".into());
    }
    Ok(path)
}

pub(crate) fn query_arg(args: &[String]) -> Option<String> {
    positional_args(args).into_iter().nth(1)
}

pub(crate) fn result_limit(args: &[String], default_limit: usize) -> usize {
    option_value(args, "-l")
        .or_else(|| option_value(args, "--limit"))
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(default_limit)
}

pub(crate) fn positional_args(args: &[String]) -> Vec<String> {
    let mut values = Vec::new();
    let mut iter = args.iter().peekable();
    while let Some(arg) = iter.next() {
        // 手写解析时必须跳过“吃值”的 option，否则 `--path foo` 里的 foo 会被误当成命令参数。
        if option_takes_value(arg)
            || (arg == "-f"
                && matches!(
                    args.first().map(String::as_str),
                    Some("node" | "files" | "affected" | "callers" | "callees" | "impact")
                ))
        {
            let _ = iter.next();
            continue;
        }
        if arg.starts_with('-') {
            continue;
        }
        values.push(arg.clone());
    }
    values
}

pub(crate) fn path_option(args: &[String]) -> Option<String> {
    option_value(args, "-p").or_else(|| option_value(args, "--path"))
}

pub(crate) fn option_value(args: &[String], name: &str) -> Option<String> {
    for idx in 0..args.len() {
        let arg = &args[idx];
        if arg == name {
            return args.get(idx + 1).cloned();
        }
        if let Some(value) = arg.strip_prefix(&format!("{name}=")) {
            return Some(value.to_owned());
        }
    }
    None
}

fn option_takes_value(arg: &str) -> bool {
    // 这个列表是 positional_args 的安全网；新增带值 option 时要同步加到这里。
    matches!(
        arg,
        "-p" | "--path"
            | "-l"
            | "--limit"
            | "-k"
            | "--kind"
            | "-d"
            | "--depth"
            | "--filter"
            | "-t"
            | "--target"
            | "--file"
            | "--format"
            | "--pattern"
            | "--max-files"
            | "--max-depth"
            | "--debounce-ms"
            | "--offset"
            | "--line"
            | "--print-config"
            | "--location"
    )
}

pub(crate) fn has_flag(args: &[String], short: &str, long: &str) -> bool {
    args.iter().any(|arg| arg == short || arg == long)
}

pub(crate) fn resolve_init_path(path_arg: Option<String>) -> PathBuf {
    absolutize(path_arg.unwrap_or_else(|| ".".to_owned()))
}

pub(crate) fn resolve_project_path(path_arg: Option<String>) -> PathBuf {
    let Some(path_arg) = path_arg else {
        let path = absolutize(".");
        // 无显式 --path 时优先沿父目录寻找已初始化根目录，让子目录里运行查询命令也能工作。
        if is_sqlite_initialized(&path) {
            return path;
        }
        return find_nearest_sqlite_root(&path).unwrap_or(path);
    };

    let path = absolutize(path_arg);
    if is_sqlite_initialized(&path) {
        return path;
    }
    path
}

pub(crate) fn find_nearest_sqlite_root(start_path: &Path) -> Option<PathBuf> {
    let mut current = start_path.to_path_buf();
    loop {
        if is_sqlite_initialized(&current) {
            return Some(current);
        }
        let parent = current.parent()?;
        // Path::parent 在根目录附近可能返回自身；显式断开，避免异常平台路径导致死循环。
        if parent == current {
            return None;
        }
        current = parent.to_path_buf();
    }
}

pub(crate) fn absolutize(path: impl AsRef<Path>) -> PathBuf {
    let path = path.as_ref();
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(path)
    }
}

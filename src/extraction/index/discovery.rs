use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::extraction::grammars::is_source_file;

use super::constants::MAX_FILE_SIZE;
use super::helpers::normalize_slashes;
use super::ignore::{
    ScopeIgnore, build_scope_ignore, discover_repo_boundaries, is_code_graph_data_path,
};

// Git 仓库优先用 git 自己的可见文件列表：它天然理解 .gitignore、
// submodule 和 untracked 文件，比手写 walk 更接近用户实际编辑的代码集合。
fn collect_git_files(
    repo_dir: &Path,
    prefix: &str,
    files: &mut HashSet<String>,
    embedded_roots: Option<&HashSet<String>>,
) -> Result<(), String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(repo_dir)
        .args([
            "ls-files",
            "-z",
            "--cached",
            "--others",
            "--exclude-standard",
            "--no-recurse-submodules",
        ])
        .output()
        .map_err(|err| {
            format!(
                "failed to run git ls-files in {}: {err}",
                repo_dir.display()
            )
        })?;
    if !output.status.success() {
        return Err(format!(
            "git ls-files failed in {}: {}",
            repo_dir.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    for rel in String::from_utf8_lossy(&output.stdout).split('\0') {
        push_git_file(prefix, rel, files, embedded_roots);
    }
    Ok(())
}

fn push_git_file(
    prefix: &str,
    rel: &str,
    files: &mut HashSet<String>,
    embedded_roots: Option<&HashSet<String>>,
) {
    if rel.is_empty() {
        return;
    }
    let joined = if prefix.is_empty() {
        normalize_slashes(rel)
    } else {
        normalize_slashes(&format!("{prefix}/{rel}"))
    };
    if is_code_graph_data_path(&joined) {
        return;
    }
    // 根仓库的 ls-files 会把嵌套仓库当普通目录列出；这里先剔除，
    // 后面再按嵌套仓库自己的 Git 视角收集，避免 ignore 语义串台。
    if embedded_roots
        .map(|roots| {
            roots
                .iter()
                .any(|root| joined.starts_with(&format!("{root}/")))
        })
        .unwrap_or(false)
    {
        return;
    }
    if is_source_file(&joined) {
        files.insert(joined);
    }
}

fn get_git_visible_files(root_dir: &Path) -> Result<Option<HashSet<String>>, String> {
    if !root_dir.join(".git").exists() || !is_git_work_tree(root_dir) {
        return Ok(None);
    }
    let (embedded_roots, submodules) = discover_repo_boundaries(root_dir);
    let embedded_set = embedded_roots.iter().cloned().collect::<HashSet<_>>();
    let mut files = HashSet::new();
    collect_git_files(root_dir, "", &mut files, Some(&embedded_set))?;
    // 嵌入式仓库有自己的 tracked/untracked 集合，必须用它自己的 cwd 查询，
    // 再加回外层相对路径前缀。
    for root in &embedded_roots {
        collect_git_files(&root_dir.join(root), root, &mut files, None)?;
    }
    files.retain(|path| !super::ignore::in_submodule(&submodules, path));
    Ok(Some(files))
}

fn is_git_work_tree(root_dir: &Path) -> bool {
    Command::new("git")
        .arg("-C")
        .arg(root_dir)
        .args(["rev-parse", "--is-inside-work-tree"])
        .output()
        .ok()
        .filter(|output| output.status.success())
        .map(|output| String::from_utf8_lossy(&output.stdout).trim() == "true")
        .unwrap_or(false)
}

pub fn scan_directory(
    root_dir: impl AsRef<Path>,
    mut on_progress: Option<&mut dyn FnMut(usize, String)>,
) -> Vec<String> {
    let root_dir = root_dir.as_ref();
    // The listing API is best effort. Index writers must not interpret a
    // failed Git listing or unreadable subtree as deleted files.
    match get_git_visible_files(root_dir) {
        Ok(Some(files)) => sorted_git_files(files, &mut on_progress),
        _ => scan_directory_walk(root_dir, &mut on_progress, &mut None),
    }
}

fn sorted_git_files(
    files: HashSet<String>,
    on_progress: &mut Option<&mut dyn FnMut(usize, String)>,
) -> Vec<String> {
    let mut files = files.into_iter().collect::<Vec<_>>();
    files.sort();
    if let Some(callback) = on_progress.as_deref_mut() {
        for (idx, file) in files.iter().enumerate() {
            callback(idx + 1, file.clone());
        }
    }
    files
}

pub(crate) fn try_scan_directory(
    root_dir: &Path,
    on_progress: &mut Option<&mut dyn FnMut(usize, String)>,
) -> Result<Vec<String>, String> {
    if let Some(files) = get_git_visible_files(root_dir)? {
        // Git can list a tracked file after it has been deleted locally.
        let mut visible = Vec::with_capacity(files.len());
        for name in sorted_git_files(files, on_progress) {
            match fs::metadata(root_dir.join(&name)) {
                Ok(meta) if meta.is_file() => visible.push(name),
                Ok(_) => {}
                Err(err)
                    if matches!(
                        err.kind(),
                        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                    ) => {}
                Err(err) => return Err(format!("failed to stat {name}: {err}")),
            }
        }
        return Ok(visible);
    }
    let mut error = None;
    let paths = scan_directory_walk(root_dir, on_progress, &mut error);
    match error {
        Some(message) => Err(message),
        None => Ok(paths),
    }
}

pub async fn scan_directory_async(
    root_dir: impl AsRef<Path>,
    on_progress: Option<&mut dyn FnMut(usize, String)>,
) -> Vec<String> {
    scan_directory(root_dir, on_progress)
}

fn scan_directory_walk(
    root_dir: &Path,
    on_progress: &mut Option<&mut dyn FnMut(usize, String)>,
    error: &mut Option<String>,
) -> Vec<String> {
    let scope_ignore = build_scope_ignore(root_dir, None);
    let mut files = Vec::new();
    let mut visited_dirs = HashSet::new();
    walk_dir(
        root_dir,
        root_dir,
        &scope_ignore,
        &mut visited_dirs,
        &mut files,
        on_progress,
        error,
    );
    files.sort();
    files
}

// Continue collecting for best-effort callers but preserve the first real
// failure. A file may legitimately disappear during the scan.
fn scan_entry<T>(result: std::io::Result<T>, path: &Path, error: &mut Option<String>) -> Option<T> {
    match result {
        Ok(value) => Some(value),
        Err(err) => {
            if err.kind() != std::io::ErrorKind::NotFound {
                error.get_or_insert_with(|| format!("failed to scan {}: {err}", path.display()));
            }
            None
        }
    }
}

fn walk_dir(
    root_dir: &Path,
    dir: &Path,
    scope_ignore: &ScopeIgnore,
    visited_dirs: &mut HashSet<PathBuf>,
    files: &mut Vec<String>,
    on_progress: &mut Option<&mut dyn FnMut(usize, String)>,
    error: &mut Option<String>,
) {
    let Some(canonical) = scan_entry(fs::canonicalize(dir), dir, error) else {
        if dir == root_dir {
            error.get_or_insert_with(|| format!("cannot scan project {}", dir.display()));
        }
        return;
    };
    if !visited_dirs.insert(canonical) {
        return;
    }
    let Some(entries) = scan_entry(fs::read_dir(dir), dir, error) else {
        return;
    };
    for entry in entries {
        let Some(entry) = scan_entry(entry, dir, error) else {
            continue;
        };
        let path = entry.path();
        let Ok(rel) = path.strip_prefix(root_dir) else {
            continue;
        };
        let rel = normalize_slashes(&rel.to_string_lossy());
        let Some(file_type) = scan_entry(entry.file_type(), &path, error) else {
            continue;
        };
        if (!file_type.is_dir() && !file_type.is_symlink() && !is_source_file(&rel))
            || scope_ignore.ignores(&rel)
        {
            continue;
        }
        if file_type.is_dir() {
            walk_dir(
                root_dir,
                &path,
                scope_ignore,
                visited_dirs,
                files,
                on_progress,
                error,
            );
            continue;
        }
        let metadata = if file_type.is_symlink() {
            fs::metadata(&path)
        } else {
            entry.metadata()
        };
        let Some(meta) = scan_entry(metadata, &path, error) else {
            continue;
        };
        if meta.is_dir() {
            walk_dir(
                root_dir,
                &path,
                scope_ignore,
                visited_dirs,
                files,
                on_progress,
                error,
            );
        } else if meta.is_file() && is_source_file(&rel) && meta.len() <= MAX_FILE_SIZE {
            files.push(rel.clone());
            if let Some(callback) = on_progress.as_deref_mut() {
                callback(files.len(), rel);
            }
        }
    }
}

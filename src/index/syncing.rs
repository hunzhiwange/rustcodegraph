//! 增量同步：比较当前源码文件与已持久化 hash，再只重建变更文件。
//!
//! removed 文件也会进入 selected_paths，让索引事务清理旧节点和边，而不是只处理还能读取到的文件。
//!
//! 预筛：先用 DB 中已存的 size/modified_at 与磁盘 metadata 比对，size+mtime 都未变的文件
//! 直接判定未变更，跳过 read_to_string + hash，避免每次单文件 watch 同步把整个项目读进内存。
//! mtime/size 只用于“快速排除”，不用于“直接判定已变更”——stat 变了仍要读内容做 hash 确认，
//! 以正确处理 mtime 变但内容相同的情况（不归入 modified）。

use std::sync::atomic::{AtomicU64, Ordering};

use super::*;

/// 累计调用 `changed_facade_files` 时实际读内容做 hash 的文件数。
/// 用于观测预筛效果（OOM 修复）：单文件改动后本轮读盘数应远小于项目文件总数。
static FACADE_FILE_CONTENT_READS: AtomicU64 = AtomicU64::new(0);

/// 读取自进程启动以来 `changed_facade_files` 读内容做 hash 的累计文件数。
pub fn facade_file_content_reads() -> u64 {
    FACADE_FILE_CONTENT_READS.load(Ordering::Relaxed)
}

/// Compatibility helper retained for callers from the old watch memory guard.
///
/// Built-in watch sync no longer skips work based on process memory, so this
/// counter no longer increments.
#[deprecated(note = "built-in watch sync no longer skips based on process memory")]
pub fn facade_watch_memory_skips() -> u64 {
    0
}

pub(super) fn sync_facade_database(
    project_root: &Path,
    started: Instant,
    progress: IndexProgressCallback<'_>,
) -> SyncResult {
    // Preserve the original SDK return type. Callers that need to distinguish
    // failure from a clean working tree use try_sync[_with_progress].
    reconcile_project(project_root, started, progress).unwrap_or_else(|err| {
        crate::errors::log_error(&format!("Sync failed: {err}"), None);
        SyncResult {
            duration_ms: started.elapsed().as_millis() as u64,
            ..Default::default()
        }
    })
}

// Compare effective paths rather than JSONC formatting, unrelated compiler
// options or the iteration order of a workspace package map.
pub(super) fn module_config_stamp(root: &Path) -> String {
    let aliases = crate::resolution::path_aliases::load_project_aliases(root);
    let packages = crate::resolution::workspace_packages::load_workspace_packages(root).map(|p| {
        p.by_name
            .into_iter()
            .collect::<std::collections::BTreeMap<_, _>>()
    });
    if aliases.is_none() && packages.is_none() {
        return "default".to_owned();
    }
    hash_content(&json!([aliases, packages]).to_string())
}

pub(super) fn save_module_config(conn: &Connection, stamp: &str) -> Result<(), String> {
    conn.execute(
        "INSERT INTO project_metadata(key,value,updated_at) VALUES ('script_module_config',?,?)
         ON CONFLICT(key) DO UPDATE SET value=excluded.value,updated_at=excluded.updated_at",
        params![stamp, now_ms()],
    )
    .map_err(|e| format!("failed to save module configuration: {e}"))?;
    Ok(())
}

pub(super) fn reconcile_project(
    project_root: &Path,
    started: Instant,
    mut progress: IndexProgressCallback<'_>,
) -> Result<SyncResult, String> {
    crate::utils::debug_rss("sync:start");
    report_step(
        &mut progress,
        "Scanning changes",
        "Finding source files",
        0,
        0,
    );
    let sources = existing_source_files(project_root)?;
    crate::utils::debug_rss("sync:after existing_source_files");
    let (changes, stamp) =
        changed_facade_files_with_progress(project_root, &sources, true, &mut progress)?;
    crate::utils::debug_rss("sync:after changed_facade_files");
    apply_changes(
        project_root,
        started,
        &sources,
        changes,
        stamp.as_deref(),
        progress,
    )
}

fn apply_changes(
    project_root: &Path,
    started: Instant,
    sources: &[String],
    changes: ChangedFiles,
    config_stamp: Option<&str>,
    mut progress: IndexProgressCallback<'_>,
) -> Result<SyncResult, String> {
    let mut changed_file_paths = Vec::new();
    changed_file_paths.extend(changes.added.iter().cloned());
    changed_file_paths.extend(changes.modified.iter().cloned());
    changed_file_paths.extend(changes.removed.iter().cloned());

    let nodes_updated = if changed_file_paths.is_empty() {
        // Files are committed before cross-file resolution. A failed or
        // interrupted batch can therefore have a clean file scan and pending work.
        report_step(
            &mut progress,
            "Scanning changes",
            "Checking pending references",
            0,
            0,
        );
        let conn = open_facade_database(project_root)?;
        if let Some(stamp) = config_stamp {
            // No existing imports used this configuration.
            report_step(
                &mut progress,
                "Scanning changes",
                "Saving module configuration",
                0,
                0,
            );
            save_module_config(&conn, stamp)?;
        }
        let (queued, pending) = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM unresolved_refs),
                    EXISTS(SELECT 1 FROM project_metadata WHERE key='pending_graph_finalization')",
                [],
                |row| Ok((row.get::<_, bool>(0)?, row.get::<_, bool>(1)?)),
            )
            .map_err(|err| format!("failed to check pending references: {err}"))?;
        if queued && !pending {
            // A queue left by an older version or populated through the SDK
            // needs the same retry guarantee before we drain its last row.
            report_step(
                &mut progress,
                "Scanning changes",
                "Recording pending graph work",
                0,
                0,
            );
            conn.execute(
                "INSERT OR IGNORE INTO project_metadata(key, value, updated_at)
                 VALUES ('pending_graph_finalization', hex(randomblob(16)), ?)",
                [now_ms()],
            )
            .map_err(|err| format!("failed to record pending graph work: {err}"))?;
        }
        drop(conn);
        if queued || pending {
            resolve_facade_reference_queue(project_root, false, &mut progress)?;
        }
        0
    } else {
        // 这里重用完整索引管线的“选中文件”模式，保证增量和全量产生同一种边解析结果。
        report_step(
            &mut progress,
            "Scanning changes",
            "Finding affected files",
            0,
            0,
        );
        let result = index_facade_changed_files(
            project_root,
            Instant::now(),
            &changes,
            sources,
            config_stamp,
            progress,
        );
        crate::utils::debug_rss("sync:after index_facade_changed_files");
        if !result.success {
            return Err(format!(
                "Failed to index changed files: {:?}",
                result.errors
            ));
        }
        result.nodes_created
    };

    Ok(SyncResult {
        files_checked: sources.len(),
        files_added: changes.added.len(),
        files_modified: changes.modified.len(),
        files_removed: changes.removed.len(),
        nodes_updated,
        duration_ms: started.elapsed().as_millis() as u64,
        changed_file_paths: (!changed_file_paths.is_empty()).then_some(changed_file_paths),
        memory_skipped: false,
    })
}

pub(super) fn changed_facade_files(project_root: &Path) -> Result<ChangedFiles, String> {
    changed_facade_files_with_progress(
        project_root,
        &existing_source_files(project_root)?,
        false,
        &mut None,
    )
    .map(|(changes, _)| changes)
}

fn changed_facade_files_with_progress(
    project_root: &Path,
    sources: &[String],
    refresh_stats: bool,
    progress: &mut IndexProgressCallback<'_>,
) -> Result<(ChangedFiles, Option<String>), String> {
    report_step(progress, "Scanning changes", "Loading file metadata", 0, 0);
    let mut conn = open_facade_database(project_root)?;
    let tracked = read_facade_file_stats(&conn)?;
    let mut verified = Vec::new();
    let current_files = sources.iter().cloned().collect::<HashSet<_>>();
    let mut changes = ChangedFiles::default();

    for path in tracked.keys() {
        if !current_files.contains(path) {
            changes.removed.push(path.clone());
        }
    }

    for path in with_progress(
        current_files.into_iter(),
        progress,
        "Scanning changes",
        "Checking files",
        64,
    ) {
        let stored = tracked.get(&path);

        // 预筛：已知文件且磁盘 size+mtime 与 DB 记录一致 → 直接判未变更，不读内容。
        // metadata 取不到（权限/竞态）时退回读内容确认，保证不漏判。
        if let Some(stored) = stored
            && stored.matches_disk(&project_root.join(&path))
        {
            continue;
        }

        // 新文件，或 stat 变了（含 stat 不可用）：读内容做 hash 确认。
        // mtime 变但内容相同时会在这里被正确归类为未变更。
        FACADE_FILE_CONTENT_READS.fetch_add(1, Ordering::Relaxed);
        let unchanged_time = check_source_change(
            project_root,
            &path,
            stored.map(|s| s.content_hash.as_str()),
            &mut changes,
        )?;
        if refresh_stats && let (Some(time), Some(stored)) = (unchanged_time, stored) {
            verified.push((path, time, &stored.content_hash));
        }
    }

    // A v5 record has millisecond precision only. Verify its content once and
    // cache the exact timestamp; also avoid rehashing timestamp-only edits.
    if !verified.is_empty() {
        report_step(
            progress,
            "Scanning changes",
            "Preparing timestamp update",
            0,
            0,
        );
        let tx = conn.transaction().map_err(|err| err.to_string())?;
        let mut update = tx.prepare(
            "UPDATE files SET modified_at = ?, modified_sub_ms = ? WHERE path = ? AND content_hash = ?",
        ).map_err(|err| err.to_string())?;
        for (path, time, hash) in with_progress(
            verified.into_iter(),
            progress,
            "Scanning changes",
            "Updating verified timestamps",
            64,
        ) {
            update
                .execute(params![
                    system_time_ms(time),
                    sub_ms_nanos(time),
                    path,
                    hash
                ])
                .map_err(|err| format!("failed to update timestamp for {path}: {err}"))?;
        }
        drop(update);
        report_step(
            progress,
            "Scanning changes",
            "Saving verified timestamps",
            0,
            0,
        );
        tx.commit()
            .map_err(|err| format!("failed to commit verified timestamps: {err}"))?;
    }
    report_step(
        progress,
        "Scanning changes",
        "Checking module configuration",
        0,
        0,
    );
    let stamp = module_config_stamp(project_root);
    let previous = read_facade_metadata(&conn, "script_module_config")?;
    let changed = previous.as_deref().unwrap_or("default") != stamp;
    if changed {
        report_step(
            progress,
            "Scanning changes",
            "Finding affected imports",
            0,
            0,
        );
        // Revisit even unresolved imports (no existing edge). The usual
        // importer expansion follows re-export chains back to their callers.
        let mut stmt = conn
            .prepare(
                "SELECT DISTINCT file_path FROM nodes WHERE kind IN ('import','export')
             AND language IN ('typescript','tsx','javascript','jsx') AND name NOT LIKE '.%'",
            )
            .map_err(|e| e.to_string())?;
        let removed = changes.removed.iter().collect::<HashSet<_>>();
        let mut rows = stmt.query([]).map_err(|e| e.to_string())?;
        let mut done = 0;
        while let Some(row) = rows.next().map_err(|e| e.to_string())? {
            let path: String = row.get(0).map_err(|e| e.to_string())?;
            if tracked.contains_key(&path) && !removed.contains(&path) {
                changes.modified.push(path);
            }
            done += 1;
            if done % 256 == 0 {
                report_step(
                    progress,
                    "Scanning changes",
                    "Finding affected imports",
                    done,
                    0,
                );
            }
        }
        report_step(
            progress,
            "Scanning changes",
            "Finding affected imports",
            done,
            done,
        );
    }
    changes.added.sort();
    changes.modified.sort();
    changes.modified.dedup();
    changes.removed.sort();
    Ok((changes, changed.then_some(stamp)))
}

fn check_source_change(
    project_root: &Path,
    path: &str,
    stored_hash: Option<&str>,
    changes: &mut ChangedFiles,
) -> Result<Option<SystemTime>, String> {
    let mut modified = None;
    let content = fs::File::open(project_root.join(path)).and_then(|file| {
        modified = file.metadata().and_then(|m| m.modified()).ok();
        std::io::read_to_string(file)
    });
    match content {
        Ok(source) => match stored_hash {
            None => changes.added.push(path.to_owned()),
            Some(hash) if hash != hash_content(&source) => changes.modified.push(path.to_owned()),
            Some(_) => return Ok(modified),
        },
        // Full indexing skips non-UTF-8 files. If a file ceased to be text
        // (or disappeared during discovery), retire its old symbols as well.
        Err(err)
            if matches!(
                err.kind(),
                std::io::ErrorKind::InvalidData | std::io::ErrorKind::NotFound
            ) =>
        {
            if stored_hash.is_some() {
                changes.removed.push(path.to_owned());
            }
        }
        Err(err) => return Err(format!("failed to read {path}: {err}")),
    }
    Ok(None)
}

/// DB 中持久化的文件 stat，用于增量同步预筛。
pub(super) struct FacadeFileStat {
    pub size: ByteSize,
    pub modified_at: TimestampMs,
    modified_sub_ms: Option<u32>,
    pub content_hash: String,
}

pub(super) fn sub_ms_nanos(time: SystemTime) -> Option<u32> {
    time.duration_since(UNIX_EPOCH)
        .ok()
        .map(|d| d.subsec_nanos() % 1_000_000)
}

impl FacadeFileStat {
    pub(super) fn matches_disk(&self, path: &Path) -> bool {
        fs::metadata(path).is_ok_and(|metadata| {
            metadata.len() as ByteSize == self.size
                && metadata.modified().is_ok_and(|time| {
                    system_time_ms(time) == self.modified_at
                        && self
                            .modified_sub_ms
                            .is_some_and(|part| sub_ms_nanos(time) == Some(part))
                })
        })
    }
}

pub(super) fn read_facade_file_stats(
    conn: &Connection,
) -> Result<HashMap<String, FacadeFileStat>, String> {
    let mut stmt = conn
        .prepare("SELECT path, size, modified_at, content_hash, modified_sub_ms FROM files")
        .map_err(|err| format!("failed to prepare file stat query: {err}"))?;
    let rows = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                FacadeFileStat {
                    size: row.get::<_, i64>(1)? as ByteSize,
                    modified_at: row.get::<_, i64>(2)? as TimestampMs,
                    content_hash: row.get::<_, String>(3)?,
                    modified_sub_ms: row.get(4)?,
                },
            ))
        })
        .map_err(|err| format!("failed to query file stats: {err}"))?;
    let mut out = HashMap::new();
    for row in rows {
        let (path, stat) = row.map_err(|err| format!("failed to read file stat row: {err}"))?;
        out.insert(path, stat);
    }
    Ok(out)
}

// Only ordinary, visible Git files can use this short path. Directory changes,
// renames with a missing endpoint, and languages with project-wide dependency
// expansion reuse the normal discovery path.
pub(super) fn sync_watch_batch(
    project_root: &Path,
    paths: &[String],
    mut progress: IndexProgressCallback<'_>,
) -> Result<SyncResult, String> {
    let started = Instant::now();
    report_step(
        &mut progress,
        "Scanning changes",
        "Checking watch batch",
        0,
        0,
    );
    if paths.is_empty()
        || paths.len() > 128
        || !project_root.join(".git").exists()
        || paths.iter().any(|path| {
            !Path::new(path)
                .components()
                .all(|part| matches!(part, std::path::Component::Normal(_)))
                || crate::directory::is_code_graph_data_dir(
                    path.split('/').next().unwrap_or_default(),
                )
                || path.contains('\\')
                || !crate::extraction::grammars::is_source_file(path)
                || !project_root.join(path).is_file()
                || {
                    let language = detect_language(path, None);
                    matches!(language, Language::C | Language::Cpp)
                        || language_requires_project_sources(language)
                }
        })
    {
        return reconcile_project(project_root, started, progress);
    }
    // Git owns discovery for these projects. Check the pathspecs against the
    // same tracked/untracked rules, falling back for embedded repositories.
    let visible = std::process::Command::new("git")
        .current_dir(project_root)
        .args([
            "--literal-pathspecs",
            "ls-files",
            "-z",
            "--cached",
            "--others",
            "--exclude-standard",
            "--",
        ])
        .args(paths)
        .output();
    let Ok(output) = visible else {
        return reconcile_project(project_root, started, progress);
    };
    let names = output.stdout.split(|b| *b == 0).collect::<HashSet<_>>();
    if !output.status.success() || paths.iter().any(|p| !names.contains(p.as_bytes())) {
        return reconcile_project(project_root, started, progress);
    }
    let conn = open_facade_database(project_root)?;
    let mut lookup = conn
        .prepare("SELECT content_hash FROM files WHERE path = ?")
        .map_err(|err| err.to_string())?;
    let mut changes = ChangedFiles::default();
    let mut sources = paths.to_vec();
    sources.sort();
    sources.dedup();
    for path in with_progress(
        sources.iter(),
        &mut progress,
        "Scanning changes",
        "Checking notified files",
        64,
    ) {
        let stored: Option<String> = lookup
            .query_row([path], |row| row.get(0))
            .optional()
            .map_err(|err| err.to_string())?;
        check_source_change(project_root, path, stored.as_deref(), &mut changes)?;
    }
    drop(lookup);
    drop(conn);
    apply_changes(project_root, started, &sources, changes, None, progress)
}

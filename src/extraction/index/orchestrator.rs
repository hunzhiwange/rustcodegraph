use std::cell::RefCell;
use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::time::{Instant, UNIX_EPOCH};

use crate::db::queries::QueryBuilder;
use crate::extraction::grammars::{
    detect_language, init_grammars, is_language_supported, language_key,
    load_grammars_for_languages,
};
use crate::extraction::tree_sitter::extract_from_source;
use crate::types::{ExtractionError, ExtractionResult, ExtractionSeverity, FileRecord, Language};

use super::constants::{
    FILE_IO_BATCH_SIZE, MAX_FILE_SIZE, PARSE_TIMEOUT_MS, WORKER_RECYCLE_INTERVAL,
};
use super::discovery::try_scan_directory;
use super::helpers::{extraction_error, hash_content};
use super::results::{GitChanges, IndexPhase, IndexProgress, IndexResult, SyncResult};

/// 负责把“发现文件 -> 解析源码 -> 写入图存储 -> 增量同步”串成一个稳定入口。
///
/// 这里持有 QueryBuilder，但解析本身仍委托给 tree-sitter 层；这样 CLI、库 API 和
/// MCP 服务都能复用同一套索引语义。
pub struct ExtractionOrchestrator<'db> {
    root_dir: PathBuf,
    queries: RefCell<QueryBuilder<'db>>,
    detected_framework_names: Option<Vec<String>>,
}

impl<'db> ExtractionOrchestrator<'db> {
    pub fn new(root_dir: impl Into<PathBuf>, queries: QueryBuilder<'db>) -> Self {
        Self {
            root_dir: root_dir.into(),
            queries: RefCell::new(queries),
            detected_framework_names: None,
        }
    }

    fn ensure_detected_frameworks(&mut self) -> Vec<String> {
        if let Some(names) = &self.detected_framework_names {
            return names.clone();
        }
        // 框架探测后续会接到这里；现在保留缓存边界，确保同一次索引中每个文件
        // 传给 extract_from_source 的框架集合一致。
        self.detected_framework_names = Some(Vec::new());
        Vec::new()
    }

    pub async fn index_all<F>(&mut self, mut on_progress: Option<F>, verbose: bool) -> IndexResult
    where
        F: FnMut(IndexProgress),
    {
        let _ = init_grammars().await;
        let start = Instant::now();
        let mut errors = Vec::new();
        let mut files_indexed = 0usize;
        let mut files_skipped = 0usize;
        let mut files_errored = 0usize;
        let mut total_nodes = 0usize;
        let mut total_edges = 0usize;

        emit_progress(&mut on_progress, IndexPhase::Scanning, 0, 0, None);
        let mut scan_cb = |current: usize, file: String| {
            emit_progress(
                &mut on_progress,
                IndexPhase::Scanning,
                current,
                0,
                Some(file),
            );
        };
        let files = match self.source_files(&mut Some(&mut scan_cb)) {
            Ok(files) => files,
            Err(error) => {
                return IndexResult {
                    success: false,
                    files_indexed: 0,
                    files_skipped: 0,
                    files_errored: 1,
                    nodes_created: 0,
                    edges_created: 0,
                    errors: vec![error],
                    duration_ms: start.elapsed().as_millis() as u64,
                };
            }
        };
        self.detected_framework_names = None;
        let framework_names = self.ensure_detected_frameworks();

        emit_progress(&mut on_progress, IndexPhase::Parsing, 0, files.len(), None);
        let mut languages = files
            .iter()
            .map(|file| detect_language(file, None))
            .collect::<Vec<_>>();
        if languages
            .iter()
            .any(|language| language_key(language) == "c")
        {
            // C/C++ 共用若干语法和头文件场景；发现 C 时预热 C++ grammar，
            // 避免后续遇到混合扩展名时重复加载。
            languages.push(Language::Cpp);
        }
        let _ = load_grammars_for_languages(&languages).await;

        // 文件内容读取仍按小批次推进，给进度回调稳定节奏，也避免大仓库里瞬间打开过多文件。
        for batch in files.chunks(FILE_IO_BATCH_SIZE) {
            for file_path in batch {
                match self.index_file_inner(file_path, &framework_names).await {
                    Ok(result) => {
                        if result.errors.is_empty() {
                            files_indexed += 1;
                        } else {
                            files_errored += 1;
                            errors.extend(result.errors.clone());
                        }
                        total_nodes += result.nodes.len();
                        total_edges += result.edges.len();
                    }
                    Err(error) => {
                        if error.code.as_deref() == Some("database_error") {
                            files_errored += 1;
                        } else {
                            files_skipped += 1;
                        }
                        errors.push(error);
                    }
                }
                emit_progress(
                    &mut on_progress,
                    IndexPhase::Parsing,
                    files_indexed + files_skipped + files_errored,
                    files.len(),
                    Some(file_path.clone()),
                );
            }
        }

        // Do not prune based on an incomplete scan or a failed replacement.
        if errors.is_empty() {
            let queries = self.queries.get_mut();
            let cleanup = queries.with_savepoint(|q| {
                let tracked = q.get_all_file_paths()?;
                let total = tracked.len();
                emit_progress(&mut on_progress, IndexPhase::Storing, 0, total, None);
                for (idx, path) in tracked.into_iter().enumerate() {
                    if files.binary_search(&path).is_err() {
                        q.delete_file(&path)?;
                    }
                    emit_progress(
                        &mut on_progress,
                        IndexPhase::Storing,
                        idx + 1,
                        total,
                        Some(path),
                    );
                }
                Ok(())
            });
            if let Err(err) = cleanup {
                files_errored += 1;
                errors.push(extraction_error(err.to_string(), None, "database_error"));
            }
        }
        emit_progress(
            &mut on_progress,
            IndexPhase::Resolving,
            files.len(),
            files.len(),
            None,
        );
        if verbose {
            let _ = (PARSE_TIMEOUT_MS, WORKER_RECYCLE_INTERVAL);
        }

        IndexResult {
            success: errors.is_empty(),
            files_indexed,
            files_skipped,
            files_errored,
            nodes_created: total_nodes,
            edges_created: total_edges,
            errors,
            duration_ms: start.elapsed().as_millis() as u64,
        }
    }

    pub async fn index_files(&mut self, file_paths: &[String]) -> IndexResult {
        let start = Instant::now();
        let framework_names = self.ensure_detected_frameworks();
        let mut out = IndexResult {
            success: true,
            files_indexed: 0,
            files_skipped: 0,
            files_errored: 0,
            nodes_created: 0,
            edges_created: 0,
            errors: Vec::new(),
            duration_ms: 0,
        };

        for file_path in file_paths {
            match self.index_file_inner(file_path, &framework_names).await {
                Ok(result) => {
                    out.files_indexed += 1;
                    out.nodes_created += result.nodes.len();
                    out.edges_created += result.edges.len();
                    out.errors.extend(result.errors);
                }
                Err(error) => {
                    out.files_errored += 1;
                    out.errors.push(error);
                }
            }
        }
        out.success = out.errors.is_empty();
        out.duration_ms = start.elapsed().as_millis() as u64;
        out
    }

    pub async fn index_file(&mut self, relative_path: &str) -> ExtractionResult {
        let framework_names = self.ensure_detected_frameworks();
        self.index_file_inner(relative_path, &framework_names)
            .await
            .unwrap_or_else(|error| ExtractionResult {
                nodes: Vec::new(),
                edges: Vec::new(),
                unresolved_references: Vec::new(),
                errors: vec![error],
                duration_ms: 0,
            })
    }

    pub async fn index_file_with_content(
        &mut self,
        relative_path: &str,
        content: &str,
    ) -> ExtractionResult {
        let framework_names = self.ensure_detected_frameworks();
        let language = detect_language(relative_path, Some(content));
        if !is_language_supported(language) {
            return ExtractionResult {
                nodes: Vec::new(),
                edges: Vec::new(),
                unresolved_references: Vec::new(),
                errors: vec![extraction_error(
                    format!("Unsupported language: {}", language_key(&language)),
                    Some(relative_path.to_owned()),
                    "unsupported_language",
                )],
                duration_ms: 0,
            };
        }

        let result = extract_from_source(
            relative_path,
            content,
            Some(language),
            Some(&framework_names),
        );
        // 即便内容来自 watcher/调用方内存，也通过同一写入路径保持图数据一致。
        let mut result = result;
        if !result
            .errors
            .iter()
            .any(|e| e.severity == ExtractionSeverity::Error)
            && let Err(error) =
                self.store_extraction_result(relative_path, content, language, 0, &result)
        {
            result.errors.push(error);
        }
        result
    }

    async fn index_file_inner(
        &mut self,
        relative_path: &str,
        framework_names: &[String],
    ) -> Result<ExtractionResult, ExtractionError> {
        let full_path = self.root_dir.join(relative_path);
        let metadata = fs::metadata(&full_path).map_err(|err| {
            extraction_error(
                format!("Unable to stat file: {err}"),
                Some(relative_path.to_owned()),
                "file_error",
            )
        })?;
        if metadata.len() > MAX_FILE_SIZE {
            return Err(extraction_error(
                "File exceeds maximum indexable size".to_owned(),
                Some(relative_path.to_owned()),
                "file_too_large",
            ));
        }
        let content = fs::read_to_string(&full_path).map_err(|err| {
            extraction_error(
                format!("Unable to read file: {err}"),
                Some(relative_path.to_owned()),
                "file_error",
            )
        })?;
        let language = detect_language(relative_path, Some(&content));
        // 不在这里拒绝 unsupported language：调用者传入的文件通常已由 discovery 过滤，
        // 直接让 extractor 返回结构化错误可以保留更完整的诊断信息。
        let result = extract_from_source(
            relative_path,
            &content,
            Some(language),
            Some(framework_names),
        );
        let modified = metadata
            .modified()
            .ok()
            .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
            .map_or(0, |time| time.as_millis() as i64);
        self.store_extraction_result(relative_path, &content, language, modified, &result)?;
        Ok(result)
    }

    fn store_extraction_result(
        &mut self,
        relative_path: &str,
        content: &str,
        language: Language,
        modified_at: i64,
        result: &ExtractionResult,
    ) -> Result<(), ExtractionError> {
        if let Some(error) = result
            .errors
            .iter()
            .find(|e| e.severity == ExtractionSeverity::Error)
        {
            return Err(error.clone());
        }
        let record = FileRecord {
            path: relative_path.to_owned(),
            content_hash: hash_content(content),
            language,
            size: content.len() as u64,
            modified_at,
            indexed_at: crate::db::migrations::current_time_millis(),
            node_count: result.nodes.len() as u64,
            errors: (!result.errors.is_empty()).then(|| result.errors.clone()),
        };
        self.queries
            .get_mut()
            .replace_extraction(&record, result)
            .map_err(|err| {
                extraction_error(
                    err.to_string(),
                    Some(relative_path.to_owned()),
                    "database_error",
                )
            })
    }

    pub async fn sync<F>(&mut self, on_progress: Option<F>) -> SyncResult
    where
        F: FnMut(IndexProgress),
    {
        let start = Instant::now();
        self.try_sync(on_progress).await.unwrap_or_else(|err| {
            crate::errors::log_error(&format!("Sync failed: {}", err.message), None);
            SyncResult {
                duration_ms: start.elapsed().as_millis() as u64,
                ..Default::default()
            }
        })
    }

    pub async fn try_sync<F>(
        &mut self,
        mut on_progress: Option<F>,
    ) -> Result<SyncResult, ExtractionError>
    where
        F: FnMut(IndexProgress),
    {
        let start = Instant::now();
        emit_progress(&mut on_progress, IndexPhase::Scanning, 0, 0, None);
        let changes = self.try_get_changed_files()?;
        let total = changes.added.len() + changes.modified.len();
        let mut changed_file_paths = Vec::with_capacity(total + changes.deleted.len());
        let mut nodes_updated = 0;
        let frameworks = self.ensure_detected_frameworks();
        emit_progress(&mut on_progress, IndexPhase::Parsing, 0, total, None);
        for (i, file) in changes.added.iter().chain(&changes.modified).enumerate() {
            nodes_updated += self.index_file_inner(file, &frameworks).await?.nodes.len();
            changed_file_paths.push(file.clone());
            emit_progress(
                &mut on_progress,
                IndexPhase::Parsing,
                i + 1,
                total,
                Some(file.clone()),
            );
        }
        let removed = changes.deleted.len();
        emit_progress(&mut on_progress, IndexPhase::Storing, 0, removed, None);
        for (i, file) in changes.deleted.iter().enumerate() {
            self.queries.get_mut().delete_file(file).map_err(|err| {
                extraction_error(err.to_string(), Some(file.clone()), "database_error")
            })?;
            changed_file_paths.push(file.clone());
            emit_progress(
                &mut on_progress,
                IndexPhase::Storing,
                i + 1,
                removed,
                Some(file.clone()),
            );
        }
        Ok(SyncResult {
            files_checked: changed_file_paths.len(),
            files_added: changes.added.len(),
            files_modified: changes.modified.len(),
            files_removed: removed,
            nodes_updated,
            duration_ms: start.elapsed().as_millis() as u64,
            changed_file_paths: Some(changed_file_paths),
        })
    }

    fn source_files(
        &self,
        progress: &mut Option<&mut dyn FnMut(usize, String)>,
    ) -> Result<Vec<String>, ExtractionError> {
        try_scan_directory(&self.root_dir, progress)
            .map_err(|err| extraction_error(err, None, "scan_error"))
    }

    pub fn get_changed_files(&self) -> GitChanges {
        self.try_get_changed_files().unwrap_or_else(|err| {
            crate::errors::log_error(&format!("Change detection failed: {}", err.message), None);
            GitChanges::default()
        })
    }

    pub fn try_get_changed_files(&self) -> Result<GitChanges, ExtractionError> {
        // Git controls visibility, not freshness. Committed edits, staged
        // renames and unsaved buffers are all relative to the stored hashes.
        let current = self.source_files(&mut None)?;
        let mut tracked = self
            .queries
            .borrow_mut()
            .get_all_files()
            .map_err(|err| extraction_error(err.to_string(), None, "database_error"))?
            .into_iter()
            .map(|f| (f.path, f.content_hash))
            .collect::<HashMap<_, _>>();
        let mut changes = GitChanges::default();
        for path in current {
            let full = self.root_dir.join(&path);
            let file = match fs::File::open(&full) {
                Ok(file) => file,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(extraction_error(e.to_string(), Some(path), "file_error")),
            };
            if file.metadata().is_ok_and(|m| m.len() > MAX_FILE_SIZE) {
                continue;
            }
            let content = match std::io::read_to_string(file) {
                Ok(content) => content,
                Err(e) if e.kind() == std::io::ErrorKind::InvalidData => continue,
                Err(e) => return Err(extraction_error(e.to_string(), Some(path), "file_error")),
            };
            match tracked.remove(&path) {
                None => changes.added.push(path),
                Some(hash) if hash != hash_content(&content) => changes.modified.push(path),
                Some(_) => {}
            }
        }
        changes.deleted = tracked.into_keys().collect();
        changes.deleted.sort_unstable();
        Ok(changes)
    }
}

fn emit_progress<F>(
    callback: &mut Option<F>,
    phase: IndexPhase,
    current: usize,
    total: usize,
    current_file: Option<String>,
) where
    F: FnMut(IndexProgress),
{
    // 所有入口复用同一个轻量回调包装，避免在主流程里散落 Option 判断。
    if let Some(callback) = callback.as_mut() {
        callback(IndexProgress {
            phase,
            current,
            total,
            current_file,
        });
    }
}

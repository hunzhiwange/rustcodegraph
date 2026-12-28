//! `CodeGraph` 索引入口的同步 facade。
//!
//! 这些方法只维护 facade 实例上的索引状态和版本戳，真正的抽取、解析和持久化在
//! `indexing.rs` / `syncing.rs` 中完成。

use super::*;

impl CodeGraph {
    pub fn index_all(&mut self, _options: IndexOptions) -> IndexResult {
        self.index_all_inner(None)
    }

    pub fn index_all_with_progress(
        &mut self,
        _options: IndexOptions,
        mut on_progress: impl FnMut(IndexProgress),
    ) -> IndexResult {
        self.index_all_inner(Some(&mut on_progress))
    }

    fn index_all_inner(&mut self, progress: IndexProgressCallback<'_>) -> IndexResult {
        self.indexing = true;
        let started = Instant::now();
        let result = index_facade_database_inner(&self.project_root, started, None, None, progress);
        if result.success && result.files_indexed > 0 {
            // 版本戳用于 `is_index_stale` 判断：只有实际写入文件后才更新，避免空项目误报新索引。
            self.index_build_info = IndexBuildInfo {
                version: Some(env!("CARGO_PKG_VERSION").to_owned()),
                extraction_version: Some(EXTRACTION_VERSION as u64),
            };
        }
        self.indexing = false;
        result
    }

    pub fn index_files(&mut self, file_paths: &[String]) -> IndexResult {
        let started = Instant::now();
        let mut selected = HashSet::new();
        for path in file_paths {
            let path = Path::new(path);
            let relative = if path.is_absolute() {
                path.strip_prefix(&self.project_root).ok().or_else(|| {
                    let root = self.project_root.canonicalize().ok()?;
                    path.strip_prefix(root).ok()
                })
            } else {
                Some(path)
            };
            let Some(relative) = relative else {
                return index_failure(format!("Path outside project: {}", path.display()), started);
            };
            let mut normalized = Vec::new();
            for part in relative.components() {
                match part {
                    std::path::Component::CurDir => (),
                    std::path::Component::Normal(segment) => {
                        normalized.push(segment.to_string_lossy())
                    }
                    _ => {
                        return index_failure(
                            format!("Invalid project path: {}", path.display()),
                            started,
                        );
                    }
                }
            }
            if !normalized.is_empty() {
                selected.insert(normalized.join("/"));
            }
        }
        if selected.is_empty() {
            return IndexResult::default();
        }
        // Preserve discovery/ignore rules and the partial transaction's
        // incoming-edge restoration. Missing selected paths remove old rows.
        let sources = match existing_source_files(&self.project_root) {
            Ok(files) => files,
            Err(err) => return index_failure(err, started),
        };
        self.indexing = true;
        let result = index_facade_database_inner(
            &self.project_root,
            started,
            Some((selected, &sources)),
            None,
            None,
        );
        self.indexing = false;
        result
    }

    pub fn sync(&mut self, _options: IndexOptions) -> SyncResult {
        sync_facade_database(&self.project_root, Instant::now(), None)
    }

    /// Like `sync`, but report failures separately from a successful no-op.
    pub fn try_sync(&mut self, _options: IndexOptions) -> Result<SyncResult, String> {
        reconcile_project(&self.project_root, Instant::now(), None)
    }

    /// Fallible sync with the same progress events as `sync_with_progress`.
    pub fn try_sync_with_progress(
        &mut self,
        _options: IndexOptions,
        mut on_progress: impl FnMut(IndexProgress),
    ) -> Result<SyncResult, String> {
        reconcile_project(&self.project_root, Instant::now(), Some(&mut on_progress))
    }

    pub fn sync_with_progress<F>(
        &mut self,
        _options: IndexOptions,
        mut on_progress: F,
    ) -> SyncResult
    where
        F: FnMut(IndexProgress),
    {
        sync_facade_database(&self.project_root, Instant::now(), Some(&mut on_progress))
    }

    /// Reconcile a watcher batch, falling back to discovery for ambiguous paths.
    pub fn sync_watch_batch_with_progress(
        &mut self,
        paths: &[String],
        mut on_progress: impl FnMut(IndexProgress),
    ) -> Result<SyncResult, String> {
        sync_watch_batch(&self.project_root, paths, Some(&mut on_progress))
    }

    pub fn is_indexing(&self) -> bool {
        self.indexing
    }
}

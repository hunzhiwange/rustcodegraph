//! 索引事务提交后的补充解析。
//!
//! 这一步把 unresolved_refs 交给 resolver，随后运行动态边合成和持久化去重；它发生在数据库已有完整节点集之后，
//! 因为继承、回调和动态分派都需要跨文件视图。

use std::sync::atomic::{AtomicU64, Ordering};

use super::*;
use crate::resolution::{lru_cache::LruCache, types::SourceFilter};

// Cache only the outcome of cheap source predicates. Nodes, edges and source
// bodies remain batch-local. Equal SHA-256 hashes share evidence across paths.
thread_local! {
    static SOURCE_FILTERS: std::cell::RefCell<LruCache<String, u8>> =
        std::cell::RefCell::new(LruCache::new(65_536));
}

/// 累计增量动态边合成回退到全量内存上下文时 load 的节点数。
/// 用于观测增量同步的内存修复（OOM）：正常增量路径应按需查 DB（计数为 0）。
/// 全量索引的正常 eager load 不计入，避免并行全量索引污染增量路径的观测值。
static FACADE_SYNTHESIS_NODES_LOADED: AtomicU64 = AtomicU64::new(0);

/// 读取自进程启动以来增量合成回退所 load 的累计节点数。
pub fn facade_synthesis_nodes_loaded() -> u64 {
    FACADE_SYNTHESIS_NODES_LOADED.load(Ordering::Relaxed)
}

pub(super) fn resolve_facade_reference_queue(
    project_root: &Path,
    full_rebuild: bool,
    progress: &mut IndexProgressCallback<'_>,
) -> usize {
    const PHASE: &str = "Synthesizing graph";
    report_step(progress, PHASE, "Loading references", 0, 0);
    let Ok(mut db) = DatabaseConnection::open(facade_database_path(project_root)) else {
        return 0;
    };
    let resolved = match db.with_deferred_wal(!full_rebuild, |db| {
        let pending = QueryBuilder::new(db.get_db())
            .get_unresolved_references_count()
            .unwrap_or(0);
        let bulk = full_rebuild && pending >= 150_000;
        if bulk {
            report_step(progress, PHASE, "Preparing edge indexes", 0, 0);
        }
        let resolved = db.with_bulk_edge_load(bulk, |db| {
            report_step(progress, PHASE, "Preparing resolver", 0, 0);
            let queries = QueryBuilder::new(db.get_db());
            let mut resolver = crate::resolution::index::create_resolver(
                project_root.to_string_lossy().into_owned(),
                queries,
            );
            crate::utils::debug_rss("resolve:before resolve_and_persist_batched");
            report_step(
                progress,
                PHASE,
                "Queued references",
                0,
                pending.max(0) as usize,
            );
            let result = resolver.resolve_and_persist_batched(
                Some(&mut |done, total| {
                    report_step(progress, PHASE, "Queued references", done, total);
                }),
                1000,
            );
            crate::utils::debug_rss("resolve:after resolve_and_persist_batched");
            report_step(progress, PHASE, "Chained calls", 0, 0);
            let chained =
                resolver.resolve_chained_calls_via_conformance_with_progress(|done, total| {
                    report_step(progress, PHASE, "Chained calls", done, total)
                });
            crate::utils::debug_rss("resolve:after chained");
            report_step(progress, PHASE, "Inherited members", 0, 0);
            let inherited_this =
                resolver.resolve_deferred_this_member_refs_with_progress(|done, total| {
                    report_step(progress, PHASE, "Inherited members", done, total)
                });
            crate::utils::debug_rss("resolve:after deferred_this");
            let resolved = result.stats.resolved as usize + chained + inherited_this;
            report_step(progress, PHASE, "Finalizing resolved edges", 0, 0);
            drop(resolver);
            if bulk {
                report_step(progress, PHASE, "Rebuilding edge indexes", 0, 0);
            }
            Ok(resolved)
        })?;
        if !full_rebuild {
            report_step(progress, PHASE, "Flushing resolved edges", 0, 0);
        }
        Ok(resolved)
    }) {
        Ok(value) => value,
        Err(_) => return 0,
    };
    crate::utils::debug_rss("resolve:after drop(resolver)");
    // 合成边依赖最新持久化结果；先释放 resolver，避免同一连接上继续借用导致后续写入受限。
    report_step(progress, PHASE, "Dynamic dispatch", 0, 0);
    let synthesized = synthesize_facade_dynamic_edges(project_root, full_rebuild, progress);
    crate::utils::debug_rss("resolve:after synthesize");
    report_step(
        progress,
        "Finalizing index",
        "Deduplicating stored edges",
        0,
        0,
    );
    let removed = dedupe_facade_persisted_edges(project_root, full_rebuild, progress);
    resolved.saturating_add(synthesized).saturating_sub(removed)
}

pub(super) fn dedupe_facade_persisted_edges(
    project_root: &Path,
    full_rebuild: bool,
    progress: &mut IndexProgressCallback<'_>,
) -> usize {
    let Ok(conn) = open_facade_database(project_root) else {
        return 0;
    };
    let Ok(mut conn) = crate::db::index::WalWriteWindow::new(conn, !full_rebuild) else {
        return 0;
    };
    let Ok(tx) = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate) else {
        return 0;
    };
    let removed = deduplicate_edge_rows(&tx, full_rebuild)
        .and_then(|count| {
            tx.commit()?;
            Ok(count)
        })
        .unwrap_or_default();
    report_step(progress, "Finalizing index", "Closing edge database", 0, 0);
    removed
}

// edges.id is AUTOINCREMENT. Persist the last reconciled ID in the same
// transaction as the cleanup so interrupted batches are picked up on retry.
fn deduplicate_edge_rows(
    tx: &rusqlite::Transaction<'_>,
    full_rebuild: bool,
) -> rusqlite::Result<usize> {
    let watermark = tx.query_row(
        "SELECT CAST(value AS INTEGER) FROM project_metadata WHERE key = 'deduplicated_edge_id'",
        [], |row| row.get::<_, i64>(0),
    ).optional()?;
    let removed = match watermark.filter(|_| !full_rebuild) {
        // Some type targets have hundreds of thousands of incoming edges.
        // Group outgoing edges of touched sources once, including older rows
        // so duplicates crossing the watermark still retain the original ID.
        Some(id) => tx.execute(
            "DELETE FROM edges WHERE id > ?1 AND id NOT IN (
                SELECT MIN(id) FROM edges WHERE source IN (
                    SELECT source FROM edges NOT INDEXED WHERE id > ?1
                )
                GROUP BY source, target, kind, COALESCE(provenance, ''),
                    CASE WHEN kind = 'calls' THEN '' ELSE COALESCE(metadata, '') END
            )",
            [id],
        )?,
        None => tx.execute(
            r#"
        DELETE FROM edges
        WHERE id NOT IN (
            SELECT MIN(id)
            FROM edges
            GROUP BY
                source,
                target,
                kind,
                COALESCE(provenance, ''),
                CASE
                    WHEN kind = 'calls' THEN ''
                    ELSE COALESCE(metadata, '')
                END
        )
        "#,
            [],
        )?,
    };
    tx.execute(
        "INSERT OR REPLACE INTO project_metadata (key, value, updated_at)
         SELECT 'deduplicated_edge_id', COALESCE(MAX(id), 0), ? FROM edges",
        [now_ms()],
    )?;
    Ok(removed)
}

pub(super) fn synthesize_facade_dynamic_edges(
    project_root: &Path,
    full_rebuild: bool,
    progress: &mut IndexProgressCallback<'_>,
) -> usize {
    let Ok(mut db) = DatabaseConnection::open(facade_database_path(project_root)) else {
        return 0;
    };
    db.with_deferred_wal(!full_rebuild, |db| {
        let count = synthesize_facade_dynamic_edges_inner(project_root, full_rebuild, db, progress);
        report_step(
            progress,
            "Synthesizing graph",
            "Finalizing dynamic edges",
            0,
            0,
        );
        Ok(count)
    })
    .unwrap_or_default()
}

fn synthesize_facade_dynamic_edges_inner(
    project_root: &Path,
    full_rebuild: bool,
    db: &mut DatabaseConnection,
    progress: &mut IndexProgressCallback<'_>,
) -> usize {
    let mut report =
        |step: &str, done, total| report_step(progress, "Synthesizing graph", step, done, total);
    report("Clearing old registrations", 0, 0);
    // Vue and Laravel registrations may change in a different file from their callers.
    // Recompute this pass's edges globally, including removal on unchanged files.
    let _ = db.get_db().exec("DELETE FROM edges WHERE provenance = 'heuristic' AND json_extract(metadata, '$.synthesizedBy') IN ('pinia-store', 'vuex-dispatch', 'laravel-event')");
    report("Loading graph context", 0, 0);
    if full_rebuild {
        // 全量索引保持原行为：一次性 load 整库节点供合成上下文做 O(1) 内存查询。
        let mut queries = QueryBuilder::new(db.get_db());
        let nodes = queries.get_all_nodes().unwrap_or_default();
        let files = queries
            .get_all_files()
            .unwrap_or_default()
            .into_iter()
            .map(|file| file.path)
            .collect::<Vec<_>>();
        let mut ctx = FacadeSynthesisContext::new(project_root.to_path_buf(), nodes, files);
        return synthesize_callback_edges_with_progress(&mut queries, &mut ctx, report);
    }

    // 增量同步：每次单文件改动都全量 load 节点是 watch OOM 的主因。改为按需查 DB，
    // 让内存占用从 O(全库) 降到 O(单次查询命中)。合成上下文用一条独立连接直查，
    // 与负责写入的 `queries` 连接互不借用。两条连接读同一 WAL 库，产出与全量等价。
    let mut queries = QueryBuilder::new(db.get_db());
    let mut ctx = match DbBackedSynthesisContext::open(project_root) {
        Some(ctx) => ctx,
        // 第二条连接打不开时退回全量内存上下文，宁可慢/吃内存也不漏合成边。
        None => {
            let nodes = queries.get_all_nodes().unwrap_or_default();
            FACADE_SYNTHESIS_NODES_LOADED.fetch_add(nodes.len() as u64, Ordering::Relaxed);
            let files = queries
                .get_all_files()
                .unwrap_or_default()
                .into_iter()
                .map(|file| file.path)
                .collect::<Vec<_>>();
            let mut ctx = FacadeSynthesisContext::new(project_root.to_path_buf(), nodes, files);
            return synthesize_callback_edges_with_progress(&mut queries, &mut ctx, report);
        }
    };
    synthesize_callback_edges_with_progress(&mut queries, &mut ctx, report)
}

/// 增量同步用的按需查询合成上下文。
///
/// 持有一条独立 `DatabaseConnection`，每个 `get_nodes_by_*` 直接查 DB，不在内存里
/// 保留整库 `Vec<Node>`。产出与 `FacadeSynthesisContext` 等价（读同一已提交索引），
/// 区别只在内存占用：从 O(全库) 降到 O(单次命中)。
struct DbBackedSynthesisContext {
    project_root: PathBuf,
    db: DatabaseConnection,
    files: Vec<String>,
    file_stats: HashMap<String, (FacadeFileStat, Option<bool>)>,
}

impl DbBackedSynthesisContext {
    fn open(project_root: &Path) -> Option<Self> {
        let mut db = DatabaseConnection::open(facade_database_path(project_root)).ok()?;
        let tracked =
            open_facade_database(project_root).and_then(|conn| read_facade_file_stats(&conn));
        let (files, file_stats) = match tracked {
            Ok(stats) => {
                let mut files: Vec<_> = stats.keys().cloned().collect();
                files.sort_unstable();
                (
                    files,
                    stats
                        .into_iter()
                        .map(|(path, stat)| (path, (stat, None)))
                        .collect(),
                )
            }
            Err(_) => (
                QueryBuilder::new(db.get_db()).get_all_file_paths().ok()?,
                HashMap::new(),
            ),
        };
        Some(Self {
            files,
            file_stats,
            project_root: project_root.to_path_buf(),
            db,
        })
    }

    fn queries(&mut self) -> QueryBuilder<'_> {
        QueryBuilder::new(self.db.get_db())
    }
}

impl ResolutionContext for DbBackedSynthesisContext {
    fn get_nodes_in_file(&mut self, file_path: &str) -> Vec<Node> {
        self.queries()
            .get_nodes_by_file(file_path)
            .unwrap_or_default()
    }

    fn get_nodes_by_name(&mut self, name: &str) -> Vec<Node> {
        self.queries().get_nodes_by_name(name).unwrap_or_default()
    }

    fn get_nodes_by_qualified_name(&mut self, qualified_name: &str) -> Vec<Node> {
        self.queries()
            .get_nodes_by_qualified_name_exact(qualified_name)
            .unwrap_or_default()
    }

    fn get_nodes_by_kind(&mut self, kind: NodeKind) -> Vec<Node> {
        self.queries().get_nodes_by_kind(kind).unwrap_or_default()
    }

    fn file_exists(&mut self, file_path: &str) -> bool {
        if self
            .queries()
            .get_file_by_path(file_path)
            .ok()
            .flatten()
            .is_some()
        {
            return true;
        }
        self.project_root.join(file_path).is_file()
    }

    fn read_file(&mut self, file_path: &str) -> Option<String> {
        fs::read_to_string(self.project_root.join(file_path)).ok()
    }

    fn read_matching_source(&mut self, path: &str, filter: SourceFilter) -> Option<String> {
        let Some((stat, disk_matches_index)) = self.file_stats.get_mut(path) else {
            return self.read_file(path).filter(|src| filter.matches(src));
        };
        let hash = &stat.content_hash;
        let bit = 1u8 << filter as u8;
        let known = SOURCE_FILTERS.with_borrow_mut(|cache| cache.get(hash));
        if known.is_some_and(|mask| mask & bit == 0)
            && *disk_matches_index
                .get_or_insert_with(|| stat.matches_disk(&self.project_root.join(path)))
        {
            return None;
        }
        let source = fs::read_to_string(self.project_root.join(path)).ok()?;
        let matches = if known.is_none() && hash_content(&source) == *hash {
            let mask = SourceFilter::mask(&source);
            SOURCE_FILTERS.with_borrow_mut(|cache| cache.set(hash.clone(), mask));
            mask & bit != 0
        } else {
            filter.matches(&source)
        };
        matches.then_some(source)
    }

    fn get_project_root(&self) -> String {
        self.project_root.to_string_lossy().into_owned()
    }

    fn get_all_files(&mut self) -> Vec<String> {
        self.files.clone()
    }

    fn javascript_candidate_files(&mut self) -> Vec<String> {
        self.queries()
            .get_javascript_candidate_files()
            .unwrap_or_else(|_| self.get_all_files())
    }

    fn get_nodes_by_lower_name(&mut self, lower_name: &str) -> Vec<Node> {
        self.queries()
            .get_nodes_by_lower_name(lower_name)
            .unwrap_or_default()
    }

    fn get_import_mappings(&mut self, file_path: &str, language: Language) -> Vec<ImportMapping> {
        self.read_file(file_path)
            .map(|content| extract_import_mappings(file_path, &content, language))
            .unwrap_or_default()
    }

    fn get_node_by_id(&mut self, id: &str) -> Option<Node> {
        self.queries().get_node_by_id(id).unwrap_or(None)
    }

    fn get_re_exports(&mut self, _file_path: &str, _language: Language) -> Vec<ReExport> {
        Vec::new()
    }

    fn list_directories(&mut self, relative_path: &str) -> Vec<String> {
        let path = self.project_root.join(relative_path);
        fs::read_dir(path)
            .ok()
            .into_iter()
            .flat_map(|entries| entries.filter_map(Result::ok))
            .filter(|entry| entry.file_type().map(|ty| ty.is_dir()).unwrap_or(false))
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect()
    }
}

pub(super) struct FacadeSynthesisContext {
    project_root: PathBuf,
    nodes: Vec<Node>,
    files: Vec<String>,
}

impl FacadeSynthesisContext {
    fn new(project_root: PathBuf, nodes: Vec<Node>, files: Vec<String>) -> Self {
        Self {
            project_root,
            nodes,
            files,
        }
    }
}

impl ResolutionContext for FacadeSynthesisContext {
    fn get_nodes_in_file(&mut self, file_path: &str) -> Vec<Node> {
        self.nodes
            .iter()
            .filter(|node| node.file_path == file_path)
            .cloned()
            .collect()
    }

    fn get_nodes_by_name(&mut self, name: &str) -> Vec<Node> {
        self.nodes
            .iter()
            .filter(|node| node.name == name)
            .cloned()
            .collect()
    }

    fn get_nodes_by_qualified_name(&mut self, qualified_name: &str) -> Vec<Node> {
        self.nodes
            .iter()
            .filter(|node| node.qualified_name == qualified_name)
            .cloned()
            .collect()
    }

    fn get_nodes_by_kind(&mut self, kind: NodeKind) -> Vec<Node> {
        self.nodes
            .iter()
            .filter(|node| node.kind == kind)
            .cloned()
            .collect()
    }

    fn file_exists(&mut self, file_path: &str) -> bool {
        // 优先使用索引中的文件列表，回退到磁盘检查以支持 resolver 读取尚未建节点的辅助文件。
        self.files.iter().any(|path| path == file_path)
            || self.project_root.join(file_path).is_file()
    }

    fn read_file(&mut self, file_path: &str) -> Option<String> {
        fs::read_to_string(self.project_root.join(file_path)).ok()
    }

    fn get_project_root(&self) -> String {
        self.project_root.to_string_lossy().into_owned()
    }

    fn get_all_files(&mut self) -> Vec<String> {
        self.files.clone()
    }

    fn get_nodes_by_lower_name(&mut self, lower_name: &str) -> Vec<Node> {
        self.nodes
            .iter()
            .filter(|node| node.name.eq_ignore_ascii_case(lower_name))
            .cloned()
            .collect()
    }

    fn get_import_mappings(&mut self, file_path: &str, language: Language) -> Vec<ImportMapping> {
        self.read_file(file_path)
            .map(|content| extract_import_mappings(file_path, &content, language))
            .unwrap_or_default()
    }

    fn get_node_by_id(&mut self, id: &str) -> Option<Node> {
        self.nodes.iter().find(|node| node.id == id).cloned()
    }

    fn get_re_exports(&mut self, _file_path: &str, _language: Language) -> Vec<ReExport> {
        Vec::new()
    }

    fn list_directories(&mut self, relative_path: &str) -> Vec<String> {
        let path = self.project_root.join(relative_path);
        fs::read_dir(path)
            .ok()
            .into_iter()
            .flat_map(|entries| entries.filter_map(Result::ok))
            .filter(|entry| entry.file_type().map(|ty| ty.is_dir()).unwrap_or(false))
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn negative_source_filter_follows_indexed_edits_and_unindexed_disk_changes() {
        let dir = std::env::temp_dir().join(format!(
            "rcg-source-filter-{}-{}",
            std::process::id(),
            now_ms()
        ));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("app.ts");
        fs::write(&path, "export function f() {}").unwrap();
        let mut graph = CodeGraph::init_sync(&dir).unwrap();
        assert!(graph.index_all(Default::default()).success);
        let mut ctx = DbBackedSynthesisContext::open(&dir).unwrap();
        assert!(
            ctx.read_matching_source("app.ts", SourceFilter::EventEmitter)
                .is_none()
        );
        drop(ctx);
        // A queued edit can already be visible on disk while the index still
        // contains the old hash. Its old negative filter must not hide the event.
        fs::write(&path, "export function f() { bus.emit('ready'); }").unwrap();
        let mut ctx = DbBackedSynthesisContext::open(&dir).unwrap();
        assert!(
            ctx.read_matching_source("app.ts", SourceFilter::EventEmitter)
                .is_some()
        );
        drop(ctx);
        assert_eq!(graph.sync(Default::default()).files_modified, 1);
        let mut ctx = DbBackedSynthesisContext::open(&dir).unwrap();
        assert!(
            ctx.read_matching_source("app.ts", SourceFilter::EventEmitter)
                .is_some()
        );
        drop(ctx);
        graph.close();
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn incremental_cleanup_matches_full_grouping_and_keeps_the_first_edge() {
        let mut db = Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE edges (id INTEGER PRIMARY KEY AUTOINCREMENT, source TEXT, target TEXT, kind TEXT, metadata TEXT, provenance TEXT);
            CREATE TABLE project_metadata (key TEXT PRIMARY KEY, value TEXT, updated_at INTEGER);
            INSERT INTO edges(source,target,kind) VALUES ('a','b','calls'),('a','b','calls');").unwrap();
        let tx = db.transaction().unwrap();
        assert_eq!(deduplicate_edge_rows(&tx, false).unwrap(), 1);
        tx.commit().unwrap();
        db.execute_batch(
            "INSERT INTO edges(source,target,kind,metadata,provenance) VALUES
           ('a','b','calls','new metadata',''), ('a','b','calls',NULL,'heuristic'),
           ('c','b','references',NULL,NULL), ('c','b','references','',''),
           ('c','b','references','keep',NULL), ('c','b','references','keep',NULL)",
        )
        .unwrap();
        let tx = db.transaction().unwrap();
        assert_eq!(deduplicate_edge_rows(&tx, false).unwrap(), 3);
        tx.rollback().unwrap();
        let tx = db.transaction().unwrap();
        assert_eq!(deduplicate_edge_rows(&tx, false).unwrap(), 3);
        assert_eq!(deduplicate_edge_rows(&tx, true).unwrap(), 0);
        let ids: String = tx
            .query_row(
                "SELECT group_concat(id) FROM (SELECT id FROM edges ORDER BY id)",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(ids, "1,4,5,7");
    }
}

//! facade 数据库索引管线。
//!
//! 这里把文件发现、原生抽取、fallback 补洞、边解析和 SQLite 持久化串成一次事务。增量索引复用同一管线，
//! 只是在写入前清理选中文件关联的旧节点、边和 unresolved refs。

use super::*;

pub(super) fn report_step(
    progress: &mut IndexProgressCallback<'_>,
    phase: &str,
    step: &str,
    current: usize,
    total: usize,
) {
    if let Some(callback) = progress {
        callback(IndexProgress {
            phase: phase.into(),
            step: Some(step.into()),
            current,
            total,
            current_file: None,
        });
    }
}

// Report completed items when the loop asks for its next item, including after
// continue and on exhaustion. Avoid allocating an event for every database row.
pub(super) fn with_progress<'a, I: ExactSizeIterator + 'a>(
    mut items: I,
    progress: &'a mut IndexProgressCallback<'_>,
    phase: &'static str,
    step: &'static str,
    interval: usize,
) -> impl Iterator<Item = I::Item> + 'a {
    let total = items.len();
    std::iter::from_fn(move || {
        let done = total - items.len();
        if total > 0 && (done == total || done.is_multiple_of(interval)) {
            report_step(progress, phase, step, done, total);
        }
        items.next()
    })
}

pub(super) fn language_requires_project_sources(language: Language) -> bool {
    matches!(
        language,
        Language::Terraform
            | Language::Solidity
            | Language::Erlang
            | Language::Vbnet
            | Language::Cobol
            | Language::Cfml
            | Language::Arkts
    )
}

// The resolver consumes its queue. Unchanged callers won't be parsed again,
// so deleting a target would otherwise permanently lose their static edges.
// Keep missing targets out of the graph until their declarations reappear.
// The source FK drops saved sites when their callers are edited or removed.
fn save_incoming_edges(
    tx: &rusqlite::Transaction<'_>,
    paths: &HashSet<String>,
    progress: &mut IndexProgressCallback<'_>,
) -> rusqlite::Result<()> {
    const PHASE: &str = "Writing database";
    report_step(progress, PHASE, "Preparing changed paths", 0, 0);
    tx.execute_batch("CREATE TEMP TABLE changed_paths(path TEXT PRIMARY KEY) WITHOUT ROWID")?;
    let mut insert = tx.prepare("INSERT INTO changed_paths VALUES (?)")?;
    for path in with_progress(paths.iter(), progress, PHASE, "Recording changed paths", 64) {
        insert.execute([path])?;
    }
    report_step(progress, PHASE, "Saving incoming references", 0, 0);
    // IDs include line numbers. Match by declaration instead, distinguishing
    // fallback IDs (file:line:kind:name) from native IDs. In name-based
    // languages a unique function can gain optional parameters. Preserve the
    // signature for overloads and for languages with signature-based dispatch.
    tx.execute_batch(
        "CREATE TEMP VIEW sync_targets AS
         SELECT MIN(n.id) AS id, n.file_path, n.language, n.kind, n.name, n.qualified_name,
                CASE WHEN n.kind IN ('function','method')
                       AND n.language IN ('typescript','tsx','javascript','jsx','python','go','rust')
                       AND COUNT(*) OVER (PARTITION BY n.file_path, n.kind, n.qualified_name) = 1
                     THEN NULL ELSE n.signature END AS signature,
                n.visibility, n.is_exported,
                instr(n.id, n.file_path || ':') = 1 AS fallback
         FROM changed_paths p CROSS JOIN nodes n ON n.file_path = p.path
         GROUP BY n.file_path, n.language, n.kind, n.name, n.qualified_name,
                  n.signature, n.visibility, n.is_exported, fallback
         HAVING COUNT(*) = 1;
         INSERT INTO pending_incoming
            (source, file_path, language, kind, name, qualified_name, signature, visibility,
             is_exported, fallback, edge_kind, metadata, line, col, provenance)
         SELECT e.source, t.file_path, t.language, t.kind, t.name, t.qualified_name,
                t.signature, t.visibility, t.is_exported, t.fallback,
                e.kind, e.metadata, e.line, e.col, e.provenance
         FROM sync_targets t
         CROSS JOIN edges e ON e.target = t.id
         WHERE e.provenance IS NOT 'heuristic'
           AND e.source NOT IN (
               SELECT n.id FROM changed_paths p CROSS JOIN nodes n ON n.file_path = p.path
           );",
    )
}

fn restore_incoming_edges(tx: &rusqlite::Transaction<'_>) -> rusqlite::Result<()> {
    tx.execute_batch(
        "CREATE TEMP TABLE restored AS
         SELECT i.rowid AS site, t.id AS target
         FROM changed_paths p CROSS JOIN pending_incoming i ON i.file_path = p.path
         JOIN sync_targets t ON t.file_path = i.file_path AND t.language = i.language
             AND t.kind = i.kind AND t.name = i.name AND t.qualified_name = i.qualified_name
             AND t.fallback = i.fallback AND t.signature IS i.signature
             AND t.visibility IS i.visibility AND t.is_exported IS i.is_exported;
         INSERT INTO edges (source, target, kind, metadata, line, col, provenance)
         SELECT i.source, r.target, i.edge_kind, i.metadata, i.line, i.col, i.provenance
         FROM restored r CROSS JOIN pending_incoming i ON i.rowid = r.site;
         DELETE FROM pending_incoming WHERE rowid IN (SELECT site FROM restored);",
    )
}

// Re-resolve direct script importers when an export changes. Only forwarding
// modules propagate that change to their own clients. Nix imports retain the
// original transitive behavior. Work on indexed paths before deleting edges.
fn expand_importers(
    project_root: &Path,
    changes: &ChangedFiles,
    selected: &mut HashSet<String>,
    progress: &mut IndexProgressCallback<'_>,
) -> Result<(), String> {
    let script = |path: &str| {
        matches!(
            detect_language(path, None),
            Language::TypeScript | Language::Tsx | Language::JavaScript | Language::Jsx
        )
    };
    let mut pending: Vec<_> = selected
        .iter()
        .filter(|path| script(path) || detect_language(path, None) == Language::Nix)
        .cloned()
        .collect();
    if pending.is_empty() {
        return Ok(());
    }
    let phase = "Scanning changes";
    report_step(progress, phase, "Finding module importers", 0, 0);
    let conn = open_facade_database(project_root)?;
    let mut lookup = || -> rusqlite::Result<()> {
        // There was no target to join before a new relative import was
        // created. Compare its possible module names against stored syntax.
        let mut added = HashSet::new();
        for path in changes.added.iter().filter(|p| script(p)) {
            added.insert(path.clone());
            for &(emitted, sources) in crate::resolution::import_resolver::TS_OUTPUT_EXTENSIONS {
                if let Some(stem) = sources.iter().find_map(|suffix| path.strip_suffix(suffix)) {
                    added.insert(format!("{stem}{emitted}"));
                }
            }
            if let Some((stem, _)) = path.rsplit_once('.') {
                added.insert(stem.to_owned());
                if let Some(dir) = stem.strip_suffix("/index") {
                    added.insert(dir.to_owned());
                }
            }
        }
        if !added.is_empty() {
            report_step(progress, phase, "Checking new module paths", 0, 0);
            let aliases = crate::resolution::path_aliases::load_project_aliases(project_root);
            let workspaces =
                crate::resolution::workspace_packages::load_workspace_packages(project_root);
            let root = project_root.to_string_lossy();
            let mut stmt = conn.prepare(
                "SELECT DISTINCT file_path, name, kind FROM nodes
                 WHERE kind IN ('import','export') AND language IN ('typescript','tsx','javascript','jsx')",
            )?;
            let mut rows = stmt.query([])?;
            let mut done = 0;
            while let Some(row) = rows.next()? {
                done += 1;
                if done % 256 == 0 {
                    report_step(progress, phase, "Checking new module paths", done, 0);
                }
                let importer: String = row.get(0)?;
                let specifier: String = row.get(1)?;
                let matches = if specifier.starts_with('.') {
                    let mut parts: Vec<_> = importer.split('/').collect();
                    parts.pop();
                    for part in specifier.split('/') {
                        match part {
                            "." | "" => {}
                            ".." => {
                                parts.pop();
                            }
                            _ => parts.push(part),
                        }
                    }
                    added.contains(parts.join("/").as_str())
                } else {
                    crate::resolution::import_resolver::module_base_paths(
                        &specifier,
                        &root,
                        aliases.as_ref(),
                        workspaces.as_ref(),
                    )
                    .iter()
                    .any(|base| added.contains(base))
                };
                if matches {
                    selected.insert(importer.clone());
                    if row.get::<_, String>(2)? == "export" {
                        pending.push(importer);
                    }
                }
            }
            report_step(progress, phase, "Checking new module paths", done, done);
        }

        let mut stmt = conn.prepare(
            "SELECT DISTINCT s.file_path, s.language = 'nix' OR e.kind = 'exports'
             FROM nodes t CROSS JOIN edges e ON e.target = t.id
             CROSS JOIN nodes s ON s.id = e.source
             WHERE e.kind IN ('imports','exports') AND t.kind = 'file'
             AND s.language IN ('nix','typescript','tsx','javascript','jsx') AND t.file_path = ?",
        )?;
        let mut visited = HashSet::new();
        while !pending.is_empty() {
            for path in with_progress(
                std::mem::take(&mut pending).into_iter(),
                progress,
                phase,
                "Resolving module importers",
                64,
            ) {
                if !visited.insert(path.clone()) {
                    continue;
                }
                let mut rows = stmt.query([path])?;
                while let Some(row) = rows.next()? {
                    let importer: String = row.get(0)?;
                    selected.insert(importer.clone());
                    if row.get::<_, bool>(1)? {
                        pending.push(importer);
                    }
                }
            }
        }
        Ok(())
    };
    lookup().map_err(|err| format!("failed to look up module importers: {err}"))
}

pub(super) fn index_facade_changed_files(
    project_root: &Path,
    started: Instant,
    changes: &ChangedFiles,
    sources: &[String],
    config_stamp: Option<&str>,
    mut progress: IndexProgressCallback<'_>,
) -> IndexResult {
    let mut selected_paths = HashSet::new();
    selected_paths.extend(changes.added.iter().cloned());
    selected_paths.extend(changes.modified.iter().cloned());
    selected_paths.extend(changes.removed.iter().cloned());
    // CUDA and Metal reuse C++ references. Header replacement consumes incoming edges;
    // requeue the C/C++ sources to restore imports/calls from unchanged callers.
    let is_gpu_source = |path: &str| {
        Path::new(path)
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| {
                ["cu", "cuh", "metal"]
                    .iter()
                    .any(|ext| e.eq_ignore_ascii_case(ext))
            })
    };
    if selected_paths
        .iter()
        .chain(sources.iter())
        .any(|path| is_gpu_source(path))
        && selected_paths
            .iter()
            .any(|path| matches!(detect_language(path, None), Language::C | Language::Cpp))
    {
        selected_paths.extend(
            sources
                .iter()
                .filter(|path| matches!(detect_language(path, None), Language::C | Language::Cpp))
                .cloned(),
        );
    }
    // These resolvers consume references across files or synthesize edges
    // between unchanged nodes. Re-extract their language set on any change.
    let affected_languages: HashSet<_> = selected_paths
        .iter()
        .map(|p| detect_language(p, None))
        .filter(|lang| language_requires_project_sources(*lang))
        .collect();
    if !affected_languages.is_empty() {
        selected_paths.extend(
            sources
                .iter()
                .filter(|p| affected_languages.contains(&detect_language(p, None)))
                .cloned(),
        );
    }
    let before_importers = selected_paths.len();
    if let Err(err) = expand_importers(project_root, changes, &mut selected_paths, &mut progress) {
        return index_failure(err, started);
    }
    let expanded_sources;
    // A full scan already supplied importer paths. Only a short watcher batch
    // can need another discovery pass for sources outside its input.
    let need_expansion = selected_paths.len() != before_importers
        && sources
            .iter()
            .filter(|p| selected_paths.contains(*p))
            .count()
            + changes.removed.len()
            < selected_paths.len();
    let sources = if need_expansion {
        report_step(
            &mut progress,
            "Scanning changes",
            "Finding importer sources",
            0,
            0,
        );
        expanded_sources = match existing_source_files(project_root) {
            Ok(sources) => sources,
            Err(err) => return index_failure(err, started),
        };
        &expanded_sources
    } else {
        sources
    };
    index_facade_database_inner(
        project_root,
        started,
        Some((selected_paths, sources)),
        config_stamp,
        progress,
    )
}

// Older external-content indexes can lack the terms removed by the
// nodes_ad trigger. Repair only this virtual-table failure, in the same
// transaction, without treating ordinary database errors as FTS failures.
fn clear_nodes(
    tx: &rusqlite::Transaction<'_>,
    path: Option<&str>,
    repaired: &mut bool,
    progress: &mut IndexProgressCallback<'_>,
) -> rusqlite::Result<()> {
    let delete = || match path {
        Some(path) => tx.execute("DELETE FROM nodes WHERE file_path = ?", [path]),
        None => tx.execute("DELETE FROM nodes", []),
    };
    match delete() {
        Err(rusqlite::Error::SqliteFailure(code, _))
            if code.extended_code == rusqlite::ffi::SQLITE_CORRUPT_VTAB
                && !*repaired
                && !tx.is_autocommit() =>
        {
            *repaired = true;
            report_step(
                progress,
                "Writing database",
                "Rebuilding search index",
                0,
                0,
            );
            tx.execute("INSERT INTO nodes_fts(nodes_fts) VALUES ('rebuild')", [])?;
            delete()?;
            Ok(())
        }
        result => result.map(|_| ()),
    }
}

pub(super) fn index_facade_database_inner(
    project_root: &Path,
    started: Instant,
    selection: Option<(HashSet<String>, &[String])>,
    config_stamp: Option<&str>,
    mut progress: IndexProgressCallback<'_>,
) -> IndexResult {
    report_step(
        &mut progress,
        "Scanning files",
        "Preparing index database",
        0,
        0,
    );
    let conn = match ensure_facade_database(project_root) {
        Ok(conn) => conn,
        Err(err) => return index_failure(err, started),
    };
    let full_rebuild = selection.is_none();
    // Capture before parsing. A config edit during indexing must be visible
    // to the next scan. An explicit SDK subset never updates the stamp.
    let full_stamp = full_rebuild.then(|| {
        report_step(
            &mut progress,
            "Scanning files",
            "Checking module configuration",
            0,
            0,
        );
        module_config_stamp(project_root)
    });
    let config_stamp = full_stamp.as_deref().or(config_stamp);
    let mut conn = match crate::db::index::WalWriteWindow::new(conn, !full_rebuild) {
        Ok(conn) => conn,
        Err(err) => return index_failure(format!("failed to defer WAL: {err}"), started),
    };
    report_step(
        &mut progress,
        "Scanning files",
        "Finding source files",
        0,
        0,
    );
    let (selected_paths, files) = match selection {
        Some((paths, sources)) => {
            let files = sources
                .iter()
                .filter(|path| paths.contains(*path))
                .cloned()
                .collect();
            (Some(paths), files)
        }
        None => match existing_source_files(project_root) {
            Ok(files) => (None, files),
            Err(err) => return index_failure(err, started),
        },
    };
    let total_files = files.len();
    let indexed_at = now_ms();
    let mut files_indexed = 0usize;
    let mut files_skipped = 0usize;
    let mut file_records = Vec::new();
    let mut nodes = Vec::new();
    let mut sources = Vec::new();
    let mut pending_edges = Vec::new();
    let mut direct_edges = Vec::new();
    let mut unresolved_refs = Vec::new();
    let framework_resolvers = get_all_framework_resolvers();

    let parse_memory_budget = crate::extraction::parse_worker::parse_memory_budget(
        crate::extraction::parse_worker::available_parse_memory(),
    );
    // Keep source/result buffering bounded while allowing idle workers to pass a slow file.
    for (batch_index, batch) in files.chunks(32).enumerate() {
        emit_index_progress(
            &mut progress,
            "Parsing code",
            batch_index * 32,
            total_files,
            None,
        );
        let prepared = crate::extraction::parse_worker::schedule_parses(
            batch,
            parse_memory_budget,
            64 * 1024 * 1024,
            |file_path| {
                // Keep the timestamp of the file we opened, before reading it.
                // A save during parsing must still be visible to the next sync.
                let file = fs::File::open(project_root.join(file_path))?;
                let modified_at = file.metadata().and_then(|m| m.modified()).ok();
                let source = std::io::read_to_string(file)?;
                let language = detect_language(file_path, Some(&source));
                let result = should_index_with_native_parser(language, &source)
                    .then(|| extract_source_now(file_path, &source, Some(language), None));
                Ok::<_, std::io::Error>((source, modified_at, language, result))
            },
        );
        for (offset, (file_path, prepared)) in batch.iter().cloned().zip(prepared).enumerate() {
            let file_index = batch_index * 32 + offset;
            emit_index_progress(
                &mut progress,
                "Parsing code",
                file_index + 1,
                total_files,
                Some(file_path.clone()),
            );
            let (source, modified_at, language, native_result) = match prepared {
                Ok(prepared) => prepared,
                Err(err)
                    if matches!(
                        err.kind(),
                        std::io::ErrorKind::InvalidData | std::io::ErrorKind::NotFound
                    ) =>
                {
                    files_skipped += 1;
                    continue;
                }
                Err(err) => {
                    return index_failure(format!("failed to read {file_path}: {err}"), started);
                }
            };
            crate::utils::debug_rss(&format!(
                "  file:start ({file_path}, lang={language:?}, native={})",
                should_index_with_native_parser(language, &source)
            ));
            let mut file_errors = Vec::new();
            let (mut file_nodes, mut file_pending_edges, mut file_edges, mut file_unresolved_refs) =
                if should_index_with_native_parser(language, &source) {
                    // 原生 tree-sitter 保留声明作用域；随后只针对语言缺口补齐节点和边。
                    crate::utils::debug_rss("    native:before extract_source_now");
                    let mut result = native_result.expect("native parse prepared");
                    crate::utils::debug_rss("    native:after extract_source_now");
                    let mut pending_edges = result
                        .unresolved_references
                        .iter()
                        // Blood paths need receiver and namespace evidence from the resolver.
                        .filter(|r| {
                            language != Language::Blood
                                || r.reference_kind != ReferenceKind::References
                        })
                        .filter_map(pending_edge_from_unresolved_reference)
                        .collect::<Vec<_>>();
                    if matches!(
                        language,
                        Language::TypeScript | Language::Tsx | Language::JavaScript | Language::Jsx
                    ) {
                        // The native queue keeps the exact import site. A second
                        // name-only edge can silently wire in an unrelated file,
                        // even when lexical resolution correctly rejects a call.
                        let bindings = result
                            .unresolved_references
                            .iter()
                            .filter(|r| r.reference_kind == ReferenceKind::Imports)
                            .map(|r| r.reference_name.as_str())
                            .collect::<HashSet<_>>();
                        pending_edges.retain(|edge| {
                            let receiver = edge.target_name.split('.').next().unwrap_or_default();
                            !matches!(edge.kind, EdgeKind::Imports | EdgeKind::Exports)
                                && (facade_pending_is_fn_ref(edge) || !bindings.contains(receiver))
                        });
                    }
                    if matches!(language, Language::C | Language::Cpp) {
                        pending_edges.retain(|edge| !facade_pending_is_fn_ref(edge));
                    }
                    for reference in &mut result.unresolved_references {
                        reference.file_path.get_or_insert_with(|| file_path.clone());
                        reference.language.get_or_insert(language);
                    }
                    let mut nodes = result.nodes;
                    apply_native_source_namespace(&file_path, &source, language, &mut nodes);
                    let mut edges = result.edges;
                    let file_node_id = format!("file:{file_path}");
                    if !nodes.iter().any(|node| node.id == file_node_id) {
                        nodes.insert(
                            0,
                            facade_file_node(&file_path, &source, language, indexed_at),
                        );
                    }
                    if language == Language::CSharp
                        && !nodes.iter().any(|node| {
                            node.file_path == file_path && facade_supertype_bearing(node.kind)
                        })
                    {
                        append_facade_csharp_inline_namespace_types(
                            &file_path,
                            &source,
                            indexed_at,
                            &file_node_id,
                            &mut nodes,
                            &mut edges,
                        );
                    }
                    let needs_csharp_fallback = language == Language::CSharp
                        && !nodes.iter().any(|node| {
                            node.file_path == file_path && facade_supertype_bearing(node.kind)
                        });
                    let needs_objc_fallback = language == Language::ObjC
                        && !nodes.iter().any(|node| {
                            node.file_path == file_path && facade_supertype_bearing(node.kind)
                        });
                    let has_cpp_pointer_class = (source.contains("class ")
                        || source.contains("struct "))
                        && source.contains('*');
                    let needs_cpp_fallback = matches!(language, Language::C | Language::Cpp)
                        && (has_cpp_pointer_class
                            || (source.contains("::")
                                && !nodes.iter().any(|node| {
                                    node.file_path == file_path
                                        && matches!(
                                            node.kind,
                                            NodeKind::Method | NodeKind::Function
                                        )
                                        && node.qualified_name.contains("::")
                                })));
                    let needs_value_ref_fallback =
                        needs_facade_value_ref_fallback(language, &source);
                    if language == Language::Java
                        || language == Language::Php
                        || needs_csharp_fallback
                        || needs_objc_fallback
                        || needs_cpp_fallback
                        || needs_value_ref_fallback
                        || (language == Language::Go
                            && go_facade_fallback_file(&file_path, &source))
                    {
                        // fallback 节点放在前面，后续去重会保留首个 id；这让补洞结果能覆盖原生抽取漏掉的结构。
                        crate::utils::debug_rss(
                            "    native:before extract_facade_symbols_rich (fallback)",
                        );
                        let (mut fallback_nodes, mut fallback_pending_edges, mut fallback_edges) =
                            extract_facade_symbols_rich(
                                &file_path,
                                &source,
                                language,
                                indexed_at,
                                &[],
                            );
                        crate::utils::debug_rss(
                            "    native:after extract_facade_symbols_rich (fallback)",
                        );
                        fallback_nodes.append(&mut nodes);
                        nodes = fallback_nodes;
                        pending_edges.append(&mut fallback_pending_edges);
                        edges.append(&mut fallback_edges);
                    }
                    crate::utils::debug_rss("    native:before framework_extraction");
                    let framework_pending_start = pending_edges.len();
                    append_facade_framework_extraction(
                        &file_path,
                        &source,
                        language,
                        &framework_resolvers,
                        &file_node_id,
                        &mut nodes,
                        &mut pending_edges,
                        &mut edges,
                    );
                    result.unresolved_references.extend(
                        // framework resolver 产出的引用也进入 unresolved_refs，复用统一 resolver 的命名解析规则。
                        pending_edges[framework_pending_start..]
                            .iter()
                            .map(|edge| facade_unresolved_reference(edge, &file_path, language)),
                    );
                    file_errors = result.errors;
                    (nodes, pending_edges, edges, result.unresolved_references)
                } else {
                    let (mut nodes, pending_edges, edges) = extract_facade_symbols_rich(
                        &file_path,
                        &source,
                        language,
                        indexed_at,
                        &framework_resolvers,
                    );
                    nodes.insert(
                        0,
                        facade_file_node(&file_path, &source, language, indexed_at),
                    );
                    let unresolved_refs = pending_edges
                        .iter()
                        .map(|edge| facade_unresolved_reference(edge, &file_path, language))
                        .collect::<Vec<_>>();
                    (nodes, pending_edges, edges, unresolved_refs)
                };
            if language == Language::CSharp {
                append_facade_csharp_inline_namespace_types(
                    &file_path,
                    &source,
                    indexed_at,
                    &format!("file:{file_path}"),
                    &mut file_nodes,
                    &mut file_edges,
                );
            }
            crate::utils::debug_rss(&format!("  file:after extract ({})", file_path));
            append_facade_function_ref_edges(
                &file_path,
                &source,
                language,
                &format!("file:{file_path}"),
                &file_nodes,
                &mut file_pending_edges,
            );
            crate::utils::debug_rss("  file:after function_ref_edges");
            append_facade_react_native_member_call_edges(
                &file_path,
                &source,
                language,
                &file_nodes,
                &mut file_pending_edges,
            );
            crate::utils::debug_rss("  file:after react_native_edges");
            append_facade_class_member_reference_edges(
                &file_path,
                &source,
                language,
                indexed_at,
                &file_nodes,
                &mut file_pending_edges,
            );
            crate::utils::debug_rss("  file:after class_member_ref_edges");
            append_facade_relation_edges(&source, language, &file_nodes, &mut file_pending_edges);
            crate::utils::debug_rss("  file:after relation_edges");
            let node_count = file_nodes.len();
            let record = FileRecord {
                path: file_path.clone(),
                content_hash: hash_content(&source),
                language,
                size: source.len() as ByteSize,
                modified_at: modified_at.map(system_time_ms).unwrap_or(0),
                indexed_at,
                node_count: node_count as u64,
                errors: (!file_errors.is_empty()).then_some(file_errors.clone()),
            };
            file_records.push((record, modified_at.and_then(sub_ms_nanos)));
            sources.push((file_path, source));
            nodes.append(&mut file_nodes);
            pending_edges.append(&mut file_pending_edges);
            direct_edges.append(&mut file_edges);
            file_unresolved_refs
                .retain(|reference| reference.reference_kind != ReferenceKind::FunctionRef);
            unresolved_refs.append(&mut file_unresolved_refs);
            files_indexed += 1;
        }
    }

    crate::utils::debug_rss(&format!(
        "inner:after extract loop ({} files, {} nodes)",
        files_indexed,
        nodes.len()
    ));
    const RESOLVE: &str = "Resolving references";
    dedupe_facade_nodes(&mut nodes, &mut progress);
    let mut edges = resolve_facade_edges_rich(
        &nodes,
        pending_edges,
        &direct_edges,
        &sources,
        &mut progress,
    );
    edges.append(&mut direct_edges);
    crate::utils::debug_rss("inner:after resolve_facade_edges_rich");
    // 这些补充边都依赖全项目节点集合，必须等所有文件抽取完成后再统一运行。
    report_step(&mut progress, RESOLVE, "Property types", 0, 0);
    edges.extend(resolve_facade_property_type_edges(&nodes, &mut progress));
    report_step(&mut progress, RESOLVE, "Value references", 0, 0);
    edges.extend(resolve_facade_value_ref_edges(
        &sources,
        &nodes,
        &mut progress,
    ));
    report_step(&mut progress, RESOLVE, "Filtering shadowed names", 0, 0);
    filter_facade_shadowed_value_ref_edges(&sources, &nodes, &mut edges, &mut progress);
    report_step(&mut progress, RESOLVE, "Python includes", 0, 0);
    edges.extend(resolve_facade_python_include_edges(
        &sources,
        &nodes,
        &mut progress,
    ));
    report_step(&mut progress, RESOLVE, "Test links", 0, 0);
    edges.extend(resolve_facade_test_file_edges(
        &sources,
        &nodes,
        &mut progress,
    ));
    dedupe_facade_edges(&mut edges, &mut progress);
    dedupe_facade_edges_by_node_names(&mut edges, &nodes, &mut progress);
    crate::utils::debug_rss("inner:after cross-file edges + dedupe");

    const WRITE: &str = "Writing database";
    report_step(&mut progress, WRITE, "Starting transaction", 0, 0);
    let tx = match conn.transaction() {
        Ok(tx) => tx,
        Err(err) => {
            return index_failure(format!("failed to start index transaction: {err}"), started);
        }
    };
    let mut repaired_fts = false;
    if full_rebuild {
        for (step, sql) in [
            ("Clearing references", "DELETE FROM unresolved_refs"),
            ("Clearing edges", "DELETE FROM edges"),
        ] {
            report_step(&mut progress, WRITE, step, 0, 0);
            if let Err(err) = tx.execute_batch(sql) {
                return index_failure(format!("failed to clear existing index: {err}"), started);
            }
        }
        report_step(&mut progress, WRITE, "Clearing nodes", 0, 0);
        if let Err(err) = clear_nodes(&tx, None, &mut repaired_fts, &mut progress) {
            return index_failure(format!("failed to clear existing nodes: {err}"), started);
        }
        report_step(&mut progress, WRITE, "Clearing files", 0, 0);
        if let Err(err) = tx.execute("DELETE FROM files", []) {
            return index_failure(format!("failed to clear existing files: {err}"), started);
        }
    } else if let Some(selected_paths) = selected_paths.as_ref() {
        if let Err(err) = save_incoming_edges(&tx, selected_paths, &mut progress) {
            return index_failure(
                format!("failed to save incoming references: {err}"),
                started,
            );
        }
        // 增量模式清理与文件相连的边，避免被删除或重命名的节点继续影响图遍历结果。
        let total = selected_paths.len();
        report_step(&mut progress, WRITE, "Clearing changed files", 0, total);
        for (done, path) in selected_paths.iter().enumerate() {
            if let Err(err) = tx.execute(
                "DELETE FROM unresolved_refs WHERE file_path = ?",
                params![path],
            ) {
                return index_failure(
                    format!("failed to clear unresolved refs for {path}: {err}"),
                    started,
                );
            }
            if let Err(err) = tx.execute(
                r#"
                DELETE FROM edges
                WHERE source IN (SELECT id FROM nodes WHERE file_path = ?)
                   OR target IN (SELECT id FROM nodes WHERE file_path = ?)
                "#,
                params![path, path],
            ) {
                return index_failure(format!("failed to clear edges for {path}: {err}"), started);
            }
            if let Err(err) = clear_nodes(&tx, Some(path), &mut repaired_fts, &mut progress) {
                return index_failure(format!("failed to clear nodes for {path}: {err}"), started);
            }
            if let Err(err) = tx.execute("DELETE FROM files WHERE path = ?", params![path]) {
                return index_failure(
                    format!("failed to clear file row for {path}: {err}"),
                    started,
                );
            }
            report_step(
                &mut progress,
                WRITE,
                "Clearing changed files",
                done + 1,
                total,
            );
        }
    }

    if let Some(stamp) = config_stamp {
        report_step(&mut progress, WRITE, "Saving module configuration", 0, 0);
        if let Err(err) = save_module_config(&tx, stamp) {
            return index_failure(err, started);
        }
    }

    // A partial sync must not mark untouched files as having been rebuilt
    // with this extractor. This also handles the first sync of an empty index.
    if files_indexed > 0 {
        report_step(&mut progress, WRITE, "Saving index version", 0, 0);
        for (key, value) in [
            ("indexed_with_version", env!("CARGO_PKG_VERSION").to_owned()),
            (
                "indexed_with_extraction_version",
                EXTRACTION_VERSION.to_string(),
            ),
        ] {
            if let Err(err) = tx.execute(
                "INSERT INTO project_metadata (key, value, updated_at)
                 SELECT ?, ?, ? WHERE NOT EXISTS (SELECT 1 FROM files)
                 ON CONFLICT(key) DO UPDATE SET
                     value = excluded.value, updated_at = excluded.updated_at",
                params![key, value, indexed_at],
            ) {
                return index_failure(format!("failed to stamp {key}: {err}"), started);
            }
        }
    }

    {
        let mut stmt = match tx.prepare(
            r#"
            INSERT INTO files
                (path, content_hash, language, size, modified_at, indexed_at, node_count, errors, modified_sub_ms)
            VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)
            "#,
        ) {
            Ok(stmt) => stmt,
            Err(err) => {
                return index_failure(format!("failed to prepare file insert: {err}"), started);
            }
        };

        for (file, sub_ms) in with_progress(file_records.iter(), &mut progress, WRITE, "Files", 64)
        {
            if let Err(err) = stmt.execute(params![
                file.path,
                file.content_hash,
                language_key(&file.language),
                file.size,
                file.modified_at,
                file.indexed_at,
                file.node_count,
                json_string_option(file.errors.as_ref()),
                sub_ms,
            ]) {
                return index_failure(format!("failed to insert file row: {err}"), started);
            }
        }
    }

    {
        let mut stmt = match tx.prepare(
            r#"
            INSERT INTO nodes (
                id, kind, name, qualified_name, file_path, language,
                start_line, end_line, start_column, end_column,
                docstring, signature, visibility,
                is_exported, is_async, is_static, is_abstract,
                decorators, type_parameters, return_type, updated_at
            )
            VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
            "#,
        ) {
            Ok(stmt) => stmt,
            Err(err) => {
                return index_failure(format!("failed to prepare node insert: {err}"), started);
            }
        };

        for node in with_progress(nodes.iter(), &mut progress, WRITE, "Nodes", 256) {
            if let Err(err) = stmt.execute(params![
                node.id,
                kind_key(node.kind),
                node.name,
                node.qualified_name,
                node.file_path,
                language_key(&node.language),
                node.start_line,
                node.end_line,
                node.start_column,
                node.end_column,
                node.docstring,
                node.signature,
                node.visibility.map(visibility_key),
                bool_int(node.is_exported),
                bool_int(node.is_async),
                bool_int(node.is_static),
                bool_int(node.is_abstract),
                json_string_option(node.decorators.as_ref()),
                json_string_option(node.type_parameters.as_ref()),
                node.return_type,
                node.updated_at,
            ]) {
                return index_failure(format!("failed to insert node {}: {err}", node.id), started);
            }
        }
    }

    {
        let mut stmt = match tx.prepare(
            r#"
            INSERT INTO edges (source, target, kind, metadata, line, col, provenance)
            VALUES (?, ?, ?, ?, ?, ?, ?)
            "#,
        ) {
            Ok(stmt) => stmt,
            Err(err) => {
                return index_failure(format!("failed to prepare edge insert: {err}"), started);
            }
        };

        for edge in with_progress(edges.iter(), &mut progress, WRITE, "Edges", 256) {
            if let Err(err) = stmt.execute(params![
                edge.source,
                edge.target,
                edge_kind_key(edge.kind),
                json_string_option(edge.ordered_metadata().as_ref()),
                edge.line,
                edge.column,
                edge.provenance.map(edge_provenance_key),
            ]) {
                return index_failure(
                    format!(
                        "failed to insert edge {} -> {}: {err}",
                        edge.source, edge.target
                    ),
                    started,
                );
            }
        }
    }

    {
        let mut stmt = match tx.prepare(
            r#"
            INSERT INTO unresolved_refs
                (from_node_id, reference_name, reference_kind, line, col, candidates, file_path, language)
            VALUES (?, ?, ?, ?, ?, ?, ?, ?)
            "#,
        ) {
            Ok(stmt) => stmt,
            Err(err) => {
                return index_failure(
                    format!("failed to prepare unresolved ref insert: {err}"),
                    started,
                );
            }
        };

        for reference in with_progress(
            unresolved_refs.iter(),
            &mut progress,
            WRITE,
            "Pending references",
            256,
        ) {
            if let Err(err) = stmt.execute(params![
                reference.from_node_id,
                reference.reference_name,
                reference_kind_key(reference.reference_kind),
                reference.line,
                reference.column,
                json_string_option(reference.candidates.as_ref()),
                reference.file_path.as_deref().unwrap_or_default(),
                reference
                    .language
                    .as_ref()
                    .map(language_key)
                    .unwrap_or_else(|| "unknown".to_owned()),
            ]) {
                return index_failure(
                    format!(
                        "failed to insert unresolved reference {} -> {}: {err}",
                        reference.from_node_id, reference.reference_name
                    ),
                    started,
                );
            }
        }
    }

    if !full_rebuild {
        report_step(&mut progress, WRITE, "Restoring incoming references", 0, 0);
        if let Err(err) = restore_incoming_edges(&tx) {
            return index_failure(
                format!("failed to restore incoming references: {err}"),
                started,
            );
        }
    }
    // Removal-only syncs can invalidate links between two unchanged files.
    // Commit the obligation with the files: the reference queue may already
    // be empty when a process exits before synthesis or deduplication.
    let needs_post_index = files_indexed > 0
        || selected_paths
            .as_ref()
            .is_some_and(|paths| !paths.is_empty());
    if needs_post_index || full_rebuild {
        report_step(&mut progress, WRITE, "Recording pending graph work", 0, 0);
        let marker = if needs_post_index {
            tx.execute(
                "INSERT OR REPLACE INTO project_metadata(key, value, updated_at)
                 VALUES ('pending_graph_finalization', hex(randomblob(16)), ?)",
                [indexed_at],
            )
        } else {
            tx.execute(
                "DELETE FROM project_metadata WHERE key='pending_graph_finalization'",
                [],
            )
        };
        if let Err(err) = marker {
            return index_failure(
                format!("failed to record pending graph work: {err}"),
                started,
            );
        }
    }
    report_step(&mut progress, WRITE, "Committing transaction", 0, 0);
    if let Err(err) = tx.commit() {
        return index_failure(
            format!("failed to commit index transaction: {err}"),
            started,
        );
    }

    if !full_rebuild {
        report_step(&mut progress, WRITE, "Checkpointing WAL", 0, 0);
        conn.fold();
    }

    crate::utils::debug_rss("inner:after tx.commit, before resolve queue");
    let post_resolution_edges = if needs_post_index {
        // resolver 和动态边合成在事务提交后运行，因为它们需要查询刚写入的完整索引。
        // full_rebuild 时全量 load 节点；增量同步走按需 DB 查询，避免单文件改动吃满内存。
        match resolve_facade_reference_queue(project_root, full_rebuild, &mut progress) {
            Ok(count) => count,
            Err(err) => return index_failure(err, started),
        }
    } else {
        0
    };
    crate::utils::debug_rss("inner:after resolve queue (DONE)");
    report_step(
        &mut progress,
        "Finalizing index",
        "Releasing index buffers",
        0,
        0,
    );
    IndexResult {
        success: true,
        files_indexed,
        files_skipped,
        files_errored: 0,
        nodes_created: nodes.len(),
        edges_created: edges.len() + post_resolution_edges,
        errors: Vec::new(),
        duration_ms: started.elapsed().as_millis() as u64,
    }
}

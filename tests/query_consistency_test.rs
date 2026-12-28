//! Small deterministic graph fixtures exercise the query layer independently
//! of parser ordering and automatic relationship inference.
use rusqlite::{Connection, params};
use rustcodegraph::graph::traversal::GraphTraverser;
use rustcodegraph::{CodeGraph, DatabaseConnection, QueryBuilder, SearchOptions, TraversalOptions};
use serde_json::json;
use std::{
    fs,
    path::PathBuf,
    sync::atomic::{AtomicUsize, Ordering},
};

struct Fixture {
    root: PathBuf,
    graph: CodeGraph,
}

impl Fixture {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let root = std::env::temp_dir().join(format!(
            "rcg-queries-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&root).unwrap();
        let graph = CodeGraph::init_sync(&root).unwrap();
        Self { root, graph }
    }
    fn path(&self) -> PathBuf {
        self.root.join(".rustcodegraph/rustcodegraph.db")
    }
    fn edges(&self, edges: &[(&str, &str, &str)]) {
        let conn = Connection::open(self.path()).unwrap();
        for &(from, to, kind) in edges {
            for id in [from, to] {
                let node_kind = if id.starts_with('T') {
                    "class"
                } else {
                    "function"
                };
                conn.execute("INSERT OR IGNORE INTO nodes(id,kind,name,qualified_name,file_path,language,start_line,end_line,start_column,end_column,updated_at)
                    VALUES (?1,?2,?1,?1,'a.ts','typescript',1,1,0,0,0)", params![id,node_kind]).unwrap();
            }
            conn.execute(
                "INSERT INTO edges(source,target,kind) VALUES(?,?,?)",
                params![from, to, kind],
            )
            .unwrap();
        }
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        self.graph.close();
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[test]
fn hierarchy_includes_subclasses_and_ancestors_but_not_siblings() {
    let mut f = Fixture::new();
    f.edges(&[
        ("TMid", "TBase", "extends"),
        ("TLeaf", "TMid", "extends"),
        ("TSibling", "TBase", "extends"),
        ("TChild", "TLeaf", "implements"),
    ]);
    let h = f.graph.get_type_hierarchy("TMid");
    assert_eq!(h.nodes.len(), 4);
    assert!(h.nodes.contains_key("TChild"));
    assert!(!h.nodes.contains_key("TSibling"));
    assert_eq!(h.edges.len(), 3);
}

#[test]
fn traversal_limits_bound_nodes_and_preserve_their_connecting_edges() {
    let f = Fixture::new();
    f.edges(&[
        ("root", "a", "calls"),
        ("root", "b", "calls"),
        ("root", "c", "calls"),
        ("b", "c", "calls"),
    ]);
    let mut db = DatabaseConnection::open(f.path()).unwrap();
    let mut queries = QueryBuilder::new(db.get_db());
    let mut traverser = GraphTraverser::new(&mut queries);
    for limit in 0..=4 {
        let opts: TraversalOptions = serde_json::from_value(json!({"limit":limit})).unwrap();
        for graph in [
            traverser.traverse_bfs("root", Some(opts.clone())).unwrap(),
            traverser.traverse_dfs("root", Some(opts)).unwrap(),
        ] {
            assert_eq!(graph.nodes.len(), limit);
            assert_eq!(graph.edges.len(), limit.saturating_sub(1));
            for edge in &graph.edges {
                assert!(
                    graph.nodes.contains_key(&edge.source)
                        && graph.nodes.contains_key(&edge.target)
                );
            }
        }
    }
}

#[test]
fn bounded_queries_use_shortest_distance_and_do_not_repeat_nodes() {
    for reverse in [false, true] {
        let mut f = Fixture::new();
        let mut links = [
            ("a", "b", "calls"),
            ("b", "x", "calls"),
            ("a", "x", "calls"),
            ("x", "c", "calls"),
            ("c", "end", "calls"),
            ("end", "a", "calls"),
            ("c", "end", "calls"),
        ];
        if reverse {
            for (from, to, _) in &mut links {
                std::mem::swap(from, to);
            }
        }
        f.edges(&links);
        let rows = if reverse {
            f.graph.get_callers("a", 3)
        } else {
            f.graph.get_callees("a", 3)
        };
        let names: Vec<_> = rows.iter().map(|row| row.node.name.as_str()).collect();
        assert_eq!(names, ["b", "x", "c", "end"]);
        if reverse {
            let impact = f.graph.get_impact_radius("a", 2);
            assert!(impact.nodes.contains_key("c"));
            assert!(!impact.nodes.contains_key("end"));
        }
    }
}

#[test]
fn impact_follows_a_shorter_path_even_when_the_long_path_is_stored_first() {
    let mut f = Fixture::new();
    f.edges(&[
        ("via", "root", "calls"),
        ("shared", "via", "calls"),
        ("shared", "root", "calls"),
        ("caller", "shared", "calls"),
    ]);
    let impact = f.graph.get_impact_radius("root", 2);
    assert!(impact.nodes.contains_key("caller"));
    assert!(
        impact
            .edges
            .iter()
            .any(|e| e.source == "shared" && e.target == "root")
    );
}

#[test]
fn search_filters_are_applied_before_limits_and_offset_is_applied_once() {
    let mut f = Fixture::new();
    let db = Connection::open(f.path()).unwrap();
    for i in 0..130 {
        let name = format!("entry{i:03}");
        let path = if i < 125 { "early.ts" } else { "late.ts" };
        db.execute("INSERT INTO nodes(id,kind,name,qualified_name,file_path,language,start_line,end_line,start_column,end_column,updated_at)
                    VALUES (?1,'function',?1,?1,?2,'typescript',1,1,0,0,0)", params![name,path]).unwrap();
    }
    let mut names = |query, limit: usize, offset: usize| {
        let opts: SearchOptions =
            serde_json::from_value(json!({"limit":limit,"offset":offset})).unwrap();
        f.graph
            .search_nodes(query, Some(opts))
            .into_iter()
            .map(|r| r.node.name)
            .collect::<Vec<_>>()
    };
    assert_eq!(
        names("path:late.ts name:entry", 2, 1),
        ["entry126", "entry127"]
    );
    assert_eq!(names("entry path:late.ts", 2, 0), ["entry125", "entry126"]);
    assert_eq!(names("", 2, 1), ["entry001", "entry002"]);
    assert!(names("entry000", 1, 1).is_empty());
    assert!(names("", 0, 0).is_empty());
}

#[test]
fn search_pages_do_not_shift_when_later_candidates_score_higher() {
    let mut f = Fixture::new();
    let db = Connection::open(f.path()).unwrap();
    // Later hits tie on FTS score but receive a higher kind bonus. Include
    // both the small-page boundary and a second ranking window.
    let tx = db.unchecked_transaction().unwrap();
    for i in 0..520 {
        let name = format!("item{i:03}");
        let kind = if (100..120).contains(&i) || i >= 500 {
            "function"
        } else {
            "variable"
        };
        tx.execute("INSERT INTO nodes(id,kind,name,qualified_name,file_path,language,start_line,end_line,start_column,end_column,updated_at)
            VALUES (?1,?2,?1,?1,'a.ts','typescript',?3,?3,0,0,0)",params![name,kind,i+1]).unwrap();
    }
    tx.commit().unwrap();
    let mut page = |limit: usize, offset: usize| {
        let opts = serde_json::from_value(json!({"limit":limit, "offset":offset})).unwrap();
        f.graph
            .search_nodes("item", Some(opts))
            .into_iter()
            .map(|hit| hit.node.id)
            .collect::<Vec<_>>()
    };
    let all = page(520, 0);
    assert_eq!(all.len(), 520);
    for offset in [0, 20, 480, 500, 520] {
        assert_eq!(page(20, offset), all[offset..(offset + 20).min(all.len())]);
    }
}

#[test]
fn case_insensitive_name_and_path_filters_preserve_unicode_case_folding() {
    let mut f = Fixture::new();
    let db = Connection::open(f.path()).unwrap();
    db.execute("INSERT INTO nodes(id,kind,name,qualified_name,file_path,language,start_line,end_line,start_column,end_column,updated_at)
        VALUES ('n','function','Étude','Étude','École.ts','typescript',1,1,0,0,0)", []).unwrap();
    let query = "name:étude path:école";
    let hits = f.graph.search_nodes(query, None);
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].node.name, "Étude");
    let opts = serde_json::from_value(json!({"caseSensitive":true})).unwrap();
    assert!(f.graph.search_nodes(query, Some(opts)).is_empty());
}

#[test]
fn sdk_applies_path_patterns_and_case_sensitive_search_before_limit() {
    let mut f = Fixture::new();
    let db = Connection::open(f.path()).unwrap();
    for (name, path) in [
        ("Render", "src/feature.ts"),
        ("render", "src/module/widget.ts"),
        ("Render", "src/generated/tool.ts"),
        ("Render", "lib/feature.ts"),
    ] {
        db.execute("INSERT INTO nodes(id,kind,name,qualified_name,file_path,language,start_line,end_line,start_column,end_column,updated_at)
            VALUES (?2,'function',?1,?1,?2,'typescript',1,1,0,0,0)",params![name,path]).unwrap();
    }
    let options = serde_json::from_value(json!({
        "includePatterns":["src/**/*.ts"],"excludePatterns":["**/generated/**"],
        "caseSensitive":true,"limit":1
    }))
    .unwrap();
    let rows = f.graph.search_nodes("render", Some(options));
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].node.file_path, "src/module/widget.ts");

    let options = serde_json::from_value(json!({
        "includePatterns":["src/**/*.ts"],"excludePatterns":["**/generated/**"]
    }))
    .unwrap();
    let mut files: Vec<_> = f
        .graph
        .search_nodes("render", Some(options))
        .into_iter()
        .map(|r| r.node.file_path)
        .collect();
    files.sort();
    assert_eq!(files, ["src/feature.ts", "src/module/widget.ts"]);
}

#[test]
fn rust_method_fallback_keeps_real_calls_and_skips_incompatible_receivers() {
    let mut f = Fixture::new();
    fs::write(
        f.root.join("counter.rs"),
        r#"
struct Counter;
impl Counter {
    fn fold(&self) -> usize { 1 }
    fn clear(&mut self) {}
}
fn actual(c: &Counter) -> usize { c.fold() }
fn commented(c: &Counter) -> usize { c.fold(/* empty */) }
fn sum(xs: &[usize]) -> usize {
    xs.iter()
        .fold(0, |a, x| a + x)
}
fn reset(c: &mut Counter) { c.clear(); }
fn unrelated(c: &mut Other) { c.clear(1); }
"#,
    )
    .unwrap();
    let mut events = Vec::new();
    let indexed = f
        .graph
        .index_all_with_progress(Default::default(), |e| events.push(e));
    assert!(indexed.success);
    let mut callers = |name| {
        let target = f.graph.get_nodes_by_name(name).remove(0);
        let mut names: Vec<_> = f
            .graph
            .get_callers(&target.id, 1)
            .into_iter()
            .map(|entry| entry.node.name)
            .collect();
        names.sort();
        names
    };
    assert_eq!(callers("fold"), ["actual", "commented"]);
    assert_eq!(callers("clear"), ["reset"]);
    let counts: Vec<_> = events
        .iter()
        .filter(|e| e.step.as_deref() == Some("Locating Rust calls"))
        .map(|e| (e.current, e.total))
        .collect();
    assert_eq!(counts, [(0, 1), (1, 1)]);
}

#[test]
fn rust_receiver_matching_does_not_use_an_unrelated_trait_file_name() {
    let mut f = Fixture::new();
    fs::write(
        f.root.join("lib.rs"),
        r#"
struct Runner;
impl Runner { fn halt(&self, code: u32) {} }
fn finish(runner: &Runner) { runner.halt(1); }
"#,
    )
    .unwrap();
    fs::write(
        f.root.join("runner_pool.rs"),
        "trait External { fn halt(&self, code: u32); }",
    )
    .unwrap();
    fs::write(
        f.root.join("other.rs"),
        "trait Other { fn halt(&self, code: u32); }",
    )
    .unwrap();
    assert!(f.graph.index_all(Default::default()).success);
    let finish = f.graph.get_nodes_by_name("finish").remove(0);
    let files = f
        .graph
        .get_callees(&finish.id, 1)
        .into_iter()
        .filter(|entry| entry.node.name == "halt")
        .map(|entry| entry.node.file_path)
        .collect::<Vec<_>>();
    assert_eq!(files, ["lib.rs"]);
}

#[test]
fn shortest_path_tracks_only_the_first_predecessor_and_handles_cycles() {
    let mut f = Fixture::new();
    f.edges(&[
        ("a", "b", "calls"),
        ("b", "c", "calls"),
        ("c", "a", "calls"),
        ("a", "c", "calls"),
        ("c", "d", "calls"),
        ("a", "d", "references"),
    ]);
    let path = f
        .graph
        .find_path("a", "d", Some(vec![rustcodegraph::EdgeKind::Calls]))
        .unwrap();
    let ids: Vec<_> = path.iter().map(|s| s.node.id.as_str()).collect();
    assert_eq!(ids, ["a", "c", "d"]);
    assert!(path[0].edge.is_none());
    assert_eq!(path[2].edge.as_ref().unwrap().source, "c");
    assert!(f.graph.find_path("d", "a", None).is_none());
    assert_eq!(f.graph.find_path("a", "a", None).unwrap().len(), 1);
}

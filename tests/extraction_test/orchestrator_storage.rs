use super::*;
use rusqlite::Connection;
use rustcodegraph::db::{index::DatabaseConnection, queries::QueryBuilder};
use rustcodegraph::extraction::index::{ExtractionOrchestrator, IndexProgress, hash_content};

fn setup(dir: &TempDir) -> (DatabaseConnection, Connection) {
    let path = dir.path().join(".rustcodegraph/rustcodegraph.db");
    let db = DatabaseConnection::initialize(&path).unwrap();
    (db, Connection::open(path).unwrap())
}

fn count(db: &Connection, sql: &str) -> i64 {
    db.query_row(sql, [], |row| row.get(0)).unwrap()
}

#[test]
fn disk_and_buffer_updates_persist_nodes_edges_and_reference_sites() {
    let dir = TempDir::new("rcg-orch-disk");
    let (mut db, raw) = setup(&dir);
    dir.write("a.ts", "export function alpha(){return missing();}");
    let mut o = ExtractionOrchestrator::new(dir.path(), QueryBuilder::new(db.get_db()));
    let result = block_on(o.index_all(None::<fn(IndexProgress)>, false));
    assert!(result.success, "{:?}", result.errors);
    assert_eq!(count(&raw, "SELECT count(*) FROM files"), 1);
    assert_eq!(
        count(&raw, "SELECT count(*) FROM nodes WHERE name='alpha'"),
        1
    );
    assert!(count(&raw, "SELECT count(*) FROM edges WHERE kind='contains'") > 0);
    assert!(
        count(
            &raw,
            "SELECT count(*) FROM unresolved_refs WHERE reference_name='missing' AND file_path='a.ts' AND language='typescript'"
        ) > 0
    );
    assert!(o.get_changed_files().added.is_empty());
    let text = "export function beta(){return next();}";
    for _ in 0..2 {
        let result = block_on(o.index_file_with_content("a.ts", text));
        assert!(result.errors.is_empty(), "{:?}", result.errors);
        assert_eq!(
            count(&raw, "SELECT count(*) FROM edges"),
            result.edges.len() as i64
        );
        assert_eq!(
            count(&raw, "SELECT count(*) FROM unresolved_refs"),
            result.unresolved_references.len() as i64
        );
    }
    assert_eq!(
        count(&raw, "SELECT count(*) FROM nodes WHERE name='alpha'"),
        0
    );
    assert_eq!(
        count(&raw, "SELECT count(*) FROM nodes WHERE name='beta'"),
        1
    );
    assert_eq!(
        raw.query_row("SELECT content_hash FROM files", [], |r| r
            .get::<_, String>(0))
            .unwrap(),
        hash_content(text)
    );
    assert_eq!(o.get_changed_files().modified, ["a.ts"]);
    let result = block_on(o.sync(None::<fn(IndexProgress)>));
    assert_eq!(result.files_modified, 1);
    assert_eq!(
        count(&raw, "SELECT count(*) FROM nodes WHERE name='alpha'"),
        1
    );
    fs::remove_file(dir.path().join("a.ts")).unwrap();
    assert_eq!(block_on(o.sync(None::<fn(IndexProgress)>)).files_removed, 1);
    for table in ["files", "nodes", "edges", "unresolved_refs"] {
        assert_eq!(count(&raw, &format!("SELECT count(*) FROM {table}")), 0);
    }
}

#[test]
fn git_sync_compares_the_index_even_after_commits_and_non_ascii_renames() {
    let dir = TempDir::new("rcg-orch-git");
    git(dir.path(), ["init", "-q"]);
    dir.write(".gitignore", ".rustcodegraph/\n");
    dir.write("目录/旧文件.ts", "export function before() {}");
    git_commit_all(dir.path(), "initial");
    let (mut db, raw) = setup(&dir);
    let mut o = ExtractionOrchestrator::new(dir.path(), QueryBuilder::new(db.get_db()));
    assert_eq!(block_on(o.sync(None::<fn(IndexProgress)>)).files_added, 1);
    git(dir.path(), ["mv", "目录/旧文件.ts", "目录/新文件.ts"]);
    let changes = o.get_changed_files();
    assert_eq!(changes.deleted, ["目录/旧文件.ts"]);
    assert_eq!(changes.added, ["目录/新文件.ts"]);
    git_commit_all(dir.path(), "rename");
    let result = block_on(o.sync(None::<fn(IndexProgress)>));
    assert_eq!((result.files_added, result.files_removed), (1, 1));
    dir.write("目录/新文件.ts", "export function after() {}");
    assert_eq!(
        block_on(o.sync(None::<fn(IndexProgress)>)).files_modified,
        1
    );
    assert_eq!(
        block_on(o.sync(None::<fn(IndexProgress)>)).files_modified,
        0
    );
    assert_eq!(
        count(&raw, "SELECT count(*) FROM nodes WHERE name='after'"),
        1
    );
}

#[test]
fn failed_replacement_keeps_the_previous_file_and_can_be_retried() {
    let dir = TempDir::new("rcg-orch-rollback");
    let (mut db, raw) = setup(&dir);
    let mut o = ExtractionOrchestrator::new(dir.path(), QueryBuilder::new(db.get_db()));
    dir.write("a.ts", "export function before(){return prior();}");
    assert!(block_on(o.index_file("a.ts")).errors.is_empty());
    raw.execute_batch(
        "CREATE TRIGGER reject_new BEFORE INSERT ON unresolved_refs
        WHEN NEW.reference_name='later' BEGIN SELECT RAISE(ABORT,'write failed'); END;",
    )
    .unwrap();
    dir.write("a.ts", "export function after(){return later();}");
    let failure = block_on(o.index_files(&["a.ts".to_owned()]));
    assert!(!failure.success && format!("{:?}", failure.errors).contains("write failed"));
    assert_eq!(
        count(&raw, "SELECT count(*) FROM nodes WHERE name='before'"),
        1
    );
    assert_eq!(
        count(&raw, "SELECT count(*) FROM nodes WHERE name='after'"),
        0
    );
    assert_eq!(o.get_changed_files().modified, ["a.ts"]);
    raw.execute_batch("DROP TRIGGER reject_new").unwrap();
    assert_eq!(
        block_on(o.sync(None::<fn(IndexProgress)>)).files_modified,
        1
    );
    assert_eq!(
        count(&raw, "SELECT count(*) FROM nodes WHERE name='after'"),
        1
    );
}

#[test]
fn full_index_prunes_removed_files_and_keeps_incoming_edges_to_stable_ids() {
    let dir = TempDir::new("rcg-orch-replace");
    let (mut db, raw) = setup(&dir);
    dir.write("api.ts", "export function handle() {return 1;}");
    dir.write("entry.ts", "export function callApi() {}");
    let mut o = ExtractionOrchestrator::new(dir.path(), QueryBuilder::new(db.get_db()));
    assert!(block_on(o.index_all(None::<fn(IndexProgress)>, false)).success);
    raw.execute_batch("INSERT INTO edges(source,target,kind) SELECT a.id,b.id,'calls' FROM nodes a,nodes b WHERE a.name='callApi' AND b.name='handle'").unwrap();
    dir.write("api.ts", "export function handle() {return 2;}");
    assert_eq!(
        block_on(o.try_sync(None::<fn(IndexProgress)>))
            .unwrap()
            .files_modified,
        1
    );
    assert_eq!(
        count(&raw, "SELECT count(*) FROM edges WHERE kind='calls'"),
        1
    );
    fs::remove_file(dir.path().join("entry.ts")).unwrap();
    assert!(block_on(o.index_all(None::<fn(IndexProgress)>, false)).success);
    assert_eq!(count(&raw, "SELECT count(*) FROM files"), 1);
    assert_eq!(
        count(&raw, "SELECT count(*) FROM nodes WHERE name='callApi'"),
        0
    );
    assert_eq!(
        count(&raw, "SELECT count(*) FROM edges WHERE kind='calls'"),
        0
    );
}

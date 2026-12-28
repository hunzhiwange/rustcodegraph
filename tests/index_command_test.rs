//! Regression coverage for issue #874: `rustcodegraph index` produced 0 nodes / 0
//! edges while `rustcodegraph init -i` worked, and appeared to wipe the graph.
//!
//! Root cause: `index` ran a full extraction against the already-populated DB
//! without clearing it first. Every file's content hash still matched, so the
//! orchestrator skipped re-inserting all of them, and the run reported its delta
//! (after - before = 0) as "0 nodes, 0 edges". The fix makes `index` a true full
//! rebuild: clear, then re-index, so it produces the same complete result as a
//! fresh `init -i`.
//!
//! Exercised end-to-end against the built binary so the CLI wiring (not just the
//! library) is covered.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rustcodegraph::CodeGraph;

const BIN: &str = env!("CARGO_BIN_EXE_rustcodegraph");
static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

fn run_codegraph(args: &[&str], cwd: &Path) -> String {
    let output = run_codegraph_raw(args, cwd);

    assert!(
        output.status.success(),
        "rustcodegraph {args:?} failed with status {:?}\nstdout:\n{}\nstderr:\n{}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );

    String::from_utf8(output.stdout).expect("stdout should be UTF-8")
}

fn run_codegraph_raw(args: &[&str], cwd: &Path) -> Output {
    Command::new(BIN)
        .args(args)
        .current_dir(cwd)
        .env("RUSTCODEGRAPH_NO_DAEMON", "1")
        .env("GIT_OPTIONAL_LOCKS", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .unwrap_or_else(|err| panic!("failed to run rustcodegraph {args:?}: {err}"))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct GraphCounts {
    nodes: u64,
    edges: u64,
}

fn graph_counts(dir: &Path) -> GraphCounts {
    let mut cg = CodeGraph::open_sync(dir).expect("CodeGraph should open");
    let stats = cg.get_stats();
    let counts = GraphCounts {
        nodes: stats.node_count,
        edges: stats.edge_count,
    };
    cg.close();
    counts
}

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(prefix: &str) -> Self {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock should be after Unix epoch")
            .as_nanos();
        let suffix = TEMP_COUNTER.fetch_add(1, Ordering::SeqCst);
        let path =
            std::env::temp_dir().join(format!("{prefix}{}-{unique}-{suffix}", std::process::id()));
        fs::create_dir(&path)
            .unwrap_or_else(|err| panic!("failed to create temp dir {}: {err}", path.display()));

        // A couple of files with a call edge so there is a non-trivial graph to
        // (fail to) reproduce.
        fs::write(
            path.join("a.ts"),
            "export function greet(name: string) { return hello(name); }\n\
             export function hello(n: string) { return 'hi ' + n; }\n",
        )
        .expect("a.ts fixture should be written");
        fs::write(
            path.join("b.ts"),
            "import { greet } from './a';\n\
             export function main() { return greet('world'); }\n",
        )
        .expect("b.ts fixture should be written");

        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

#[test]
fn sync_upgrades_a_v5_database_without_losing_existing_nodes() {
    let dir = TempDir::new("codegraph-upgrade-v5-");
    run_codegraph(&["init", "-i"], dir.path());
    let original = graph_counts(dir.path());
    let path = dir.path().join(".rustcodegraph/rustcodegraph.db");
    let db = rusqlite::Connection::open(&path).unwrap();
    db.execute_batch(
        "DROP TABLE pending_incoming;
        ALTER TABLE files DROP COLUMN modified_sub_ms;
        UPDATE schema_versions SET version=5 WHERE version=6;",
    )
    .unwrap();
    drop(db);
    let output = run_codegraph_raw(&["sync"], dir.path());
    assert!(output.status.success(), "{output:?}");
    assert!(String::from_utf8_lossy(&output.stdout).contains("Synced 0 changed"));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("Preparing timestamp update"), "{stderr}");
    assert!(
        stderr.contains("Updating verified timestamps  2/2"),
        "{stderr}"
    );
    assert!(stderr.contains("Saving verified timestamps"), "{stderr}");
    let second = run_codegraph_raw(&["sync"], dir.path());
    assert!(second.status.success(), "{second:?}");
    assert!(!String::from_utf8_lossy(&second.stderr).contains("Updating verified timestamps"));
    assert_eq!(graph_counts(dir.path()), original);
    let db = rusqlite::Connection::open(&path).unwrap();
    assert_eq!(
        db.query_row("SELECT MAX(version) FROM schema_versions", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        6
    );
    assert_eq!(
        db.query_row("SELECT COUNT(*) FROM pending_incoming", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        0
    );
    db.prepare("SELECT modified_sub_ms FROM files").unwrap();
}

#[test]
fn locked_index_is_never_replaced_by_init() {
    let dir = TempDir::new("codegraph-busy-init-");
    run_codegraph(&["init", "-i"], dir.path());
    let original = graph_counts(dir.path());
    assert!(original.nodes > 0);
    let db =
        rusqlite::Connection::open(dir.path().join(".rustcodegraph/rustcodegraph.db")).unwrap();
    // Rollback journal mode makes a schema query wait behind an exclusive writer.
    db.execute_batch("PRAGMA journal_mode=DELETE; BEGIN EXCLUSIVE")
        .unwrap();
    let output = run_codegraph_raw(&["init"], dir.path());
    db.execute_batch("ROLLBACK").unwrap();
    drop(db);
    assert!(!output.status.success(), "{output:?}");
    assert_eq!(graph_counts(dir.path()), original);
    run_codegraph(&["init"], dir.path());
    assert_eq!(graph_counts(dir.path()), original);
}

#[test]
fn sdk_initializes_outside_the_source_checkout() {
    const CHILD: &str = "RCG_TEST_SDK_INIT_CHILD";
    if std::env::var_os(CHILD).is_some() {
        let mut graph = CodeGraph::init_sync(std::env::current_dir().unwrap()).unwrap();
        assert!(graph.index_all(Default::default()).success);
        assert!(!graph.get_nodes_by_name("greet").is_empty());
        graph.close();
        return;
    }
    let dir = TempDir::new("codegraph-sdk-init-");
    let output = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "sdk_initializes_outside_the_source_checkout"])
        .env(CHILD, "1")
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert!(graph_counts(dir.path()).nodes > 0);
}

#[test]
fn cross_file_links_match_rebuild_after_moving_declarations() {
    let dir = TempDir::new("codegraph-move-");
    let java = dir.path().join("Lib.java");
    let declaration = "class Lib {\n  static int alpha() {return 1;}\n}\n";
    fs::write(&java, declaration).unwrap();
    fs::write(
        dir.path().join("Client.java"),
        "class Client {\n int caller() { return Lib.alpha(); }\n}\n",
    )
    .unwrap();
    fs::write(dir.path().join("lib.py"), "def compute():\n    return 1\n").unwrap();
    fs::write(
        dir.path().join("client.py"),
        "from lib import compute\ndef run():\n    return compute()\n",
    )
    .unwrap();
    run_codegraph(&["init", "-i"], dir.path());
    let db =
        rusqlite::Connection::open(dir.path().join(".rustcodegraph/rustcodegraph.db")).unwrap();
    let links = || {
        db.prepare(
            "SELECT s.id, t.id, e.kind, e.metadata FROM edges e
            JOIN nodes s ON s.id = e.source JOIN nodes t ON t.id = e.target
            WHERE s.file_path <> t.file_path ORDER BY 1,2,3,4",
        )
        .unwrap()
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, Option<String>>(3)?,
            ))
        })
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap()
    };
    fs::write(&java, format!("\n{declaration}")).unwrap();
    run_codegraph(&["sync"], dir.path());
    let incremental = links();
    assert!(
        incremental
            .iter()
            .any(|(_, target, _, _)| target.starts_with("Lib.java:"))
    );
    for (_, _, _, metadata) in &incremental {
        if let Some(raw) = metadata {
            let sorted: std::collections::BTreeMap<String, serde_json::Value> =
                serde_json::from_str(raw).unwrap();
            assert_eq!(&serde_json::to_string(&sorted).unwrap(), raw);
        }
    }
    run_codegraph(&["index"], dir.path());
    assert_eq!(incremental, links());
}

#[test]
fn project_commands_respect_the_explicit_path_from_another_project() {
    let cwd = TempDir::new("codegraph-current-");
    let target = TempDir::new("codegraph-target-");
    let path = target.path().to_str().unwrap();
    let path_arg = format!("--path={path}");
    run_codegraph(&["init", "-i"], cwd.path());
    run_codegraph(&["init", "-p", path], cwd.path());
    assert!(
        target
            .path()
            .join(".rustcodegraph/rustcodegraph.db")
            .is_file()
    );
    run_codegraph(&["index", "-q", "--path", path], cwd.path());
    assert!(graph_counts(target.path()).nodes > 0);
    fs::write(target.path().join("new.ts"), "export function newFile() {}").unwrap();
    let summary = run_codegraph(&["sync", "-p", path], cwd.path());
    assert!(summary.contains("1 added"), "{summary}");
    let status = run_codegraph(&["status", "--json", &path_arg], cwd.path());
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&status).unwrap()["fileCount"],
        3
    );

    let lock = ".rustcodegraph/rustcodegraph.lock";
    fs::write(cwd.path().join(lock), "current").unwrap();
    fs::write(target.path().join(lock), "target").unwrap();
    run_codegraph(&["unlock", "-p", path], cwd.path());
    assert!(!target.path().join(lock).exists());
    assert!(cwd.path().join(lock).is_file());
    for args in [
        vec!["uninit", "-f", "-p"],
        vec!["uninit", "--path", "--force"],
        vec!["uninit", "-f", "--path="],
        vec!["uninit", "-f", path, "--path", "."],
    ] {
        assert!(!run_codegraph_raw(&args, cwd.path()).status.success());
    }
    assert!(target.path().join(".rustcodegraph").is_dir());
    run_codegraph(&["uninit", "--force", &path_arg], cwd.path());
    assert!(!target.path().join(".rustcodegraph").exists());
    assert!(cwd.path().join(lock).is_file());
}

#[test]
fn sync_retries_unfinished_reference_batches_without_another_edit() {
    let dir = TempDir::new("codegraph-sync-queue-");
    run_codegraph(&["init", "-i"], dir.path());
    let db =
        rusqlite::Connection::open(dir.path().join(".rustcodegraph/rustcodegraph.db")).unwrap();
    db.execute_batch("CREATE TRIGGER fail_ack BEFORE DELETE ON unresolved_refs BEGIN SELECT RAISE(ABORT, 'failed queue write'); END").unwrap();
    fs::write(
        dir.path().join("other.ts"),
        "import { greet } from './a';\nexport function other() { return greet('hello'); }",
    )
    .unwrap();
    let output = run_codegraph_raw(&["sync"], dir.path());
    assert!(!output.status.success(), "{output:?}");
    assert!(String::from_utf8_lossy(&output.stderr).contains("failed queue write"));
    let pending = || {
        db.query_row("SELECT COUNT(*) FROM unresolved_refs", [], |r| {
            r.get::<_, i64>(0)
        })
        .unwrap()
    };
    assert!(pending() > 0);
    db.execute_batch("DROP TRIGGER fail_ack").unwrap();
    let retry = run_codegraph_raw(&["sync"], dir.path());
    assert!(retry.status.success(), "{retry:?}");
    assert!(String::from_utf8_lossy(&retry.stderr).contains("Checking pending references"));
    assert!(String::from_utf8_lossy(&retry.stderr).contains("Queued references"));
    assert_eq!(pending(), 0);
    let calls = db.query_row(
        "SELECT COUNT(*) FROM edges e JOIN nodes s ON e.source = s.id JOIN nodes t ON e.target = t.id
         WHERE e.kind = 'calls' AND s.name = 'other' AND t.name = 'greet'",
        [], |row| row.get::<_, i64>(0)).unwrap();
    assert_eq!(calls, 1);
}

#[test]
fn sync_reports_failed_writes_and_retries_the_change() {
    let dir = TempDir::new("codegraph-sync-failure-");
    run_codegraph(&["init", "-i"], dir.path());
    let db =
        rusqlite::Connection::open(dir.path().join(".rustcodegraph/rustcodegraph.db")).unwrap();
    db.execute_batch("CREATE TRIGGER fail_sync BEFORE INSERT ON files BEGIN SELECT RAISE(ABORT, 'failed test write'); END").unwrap();
    fs::write(dir.path().join("a.ts"), "export function changed() {}").unwrap();
    let output = run_codegraph_raw(&["sync"], dir.path());
    assert!(!output.status.success(), "{output:?}");
    assert!(!String::from_utf8_lossy(&output.stdout).contains("Synced"));
    assert!(String::from_utf8_lossy(&output.stderr).contains("failed test write"));
    db.execute_batch("DROP TRIGGER fail_sync").unwrap();
    assert!(run_codegraph(&["sync"], dir.path()).contains("1 modified"));
}

#[test]
fn failed_git_listing_preserves_the_existing_index() {
    let dir = TempDir::new("codegraph-git-list-");
    assert!(
        Command::new("git")
            .args(["init", "-q"])
            .current_dir(dir.path())
            .status()
            .unwrap()
            .success()
    );
    run_codegraph(&["init", "-i"], dir.path());
    let before = graph_counts(dir.path());
    assert!(before.edges > 0);
    // Only the child receives the invalid Git index. The actual repository
    // and concurrent tests retain their normal Git state.
    let invalid = dir.path().join("invalid-index");
    fs::write(&invalid, "incomplete").unwrap();
    for command in ["sync", "index"] {
        let result = Command::new(BIN)
            .arg(command)
            .current_dir(dir.path())
            .env("GIT_INDEX_FILE", &invalid)
            .output()
            .unwrap();
        assert!(!result.status.success(), "{result:?}");
        assert!(
            String::from_utf8_lossy(&result.stderr).contains("git ls-files"),
            "{result:?}"
        );
        assert_eq!(graph_counts(dir.path()), before);
    }
    fs::remove_file(dir.path().join("a.ts")).unwrap();
    fs::remove_file(dir.path().join("b.ts")).unwrap();
    assert!(run_codegraph(&["sync"], dir.path()).contains("2 removed"));
    assert_eq!(graph_counts(dir.path()).nodes, 0);
}

#[test]
fn index_and_sync_do_not_refresh_the_git_index() {
    let temp_dir = TempDir::new("codegraph-git-index-");
    for args in [&["init", "-q"][..], &["add", "a.ts"][..]] {
        let output = Command::new("git")
            .args(args)
            .current_dir(temp_dir.path())
            .output()
            .expect("Git should run");
        assert!(output.status.success(), "{output:?}");
    }
    run_codegraph(&["init"], temp_dir.path());

    // A timestamp-only change makes ordinary `git status` write refreshed stat data.
    fs::OpenOptions::new()
        .write(true)
        .open(temp_dir.path().join("a.ts"))
        .and_then(|file| file.set_modified(UNIX_EPOCH + Duration::from_secs(1_700_000_000)))
        .expect("tracked fixture timestamp should be changed");
    let git_index = temp_dir.path().join(".git/index");
    let original = fs::read(&git_index).expect("Git index should exist");

    for command in ["index", "sync"] {
        run_codegraph(&[command], temp_dir.path());
        assert!(
            fs::read(&git_index).expect("Git index should still exist") == original,
            "rustcodegraph {command} refreshed the Git index"
        );
    }
}

mod codegraph_index_full_re_index_keeps_the_graph_populated_874 {
    use super::*;

    #[test]
    fn init_without_index_only_initializes_the_database() {
        let temp_dir = TempDir::new("codegraph-index-cmd-");

        let out = run_codegraph(&["init"], temp_dir.path());
        let after_init = graph_counts(temp_dir.path());
        assert!(out.contains("Initialized RustCodeGraph"), "{out}");
        assert!(!out.contains("Indexed "), "{out}");
        assert_eq!(after_init.nodes, 0);
        assert_eq!(after_init.edges, 0);

        run_codegraph(&["init", "-i"], temp_dir.path());
        let after_index = graph_counts(temp_dir.path());
        assert!(after_index.nodes > 0);
        assert!(after_index.edges > 0);
    }

    #[test]
    fn reproduces_inits_node_edge_counts_instead_of_emptying_the_index() {
        let temp_dir = TempDir::new("codegraph-index-cmd-");

        run_codegraph(&["init", "-i"], temp_dir.path());
        let after_init = graph_counts(temp_dir.path());
        assert!(after_init.nodes > 0);
        assert!(after_init.edges > 0);

        let out = run_codegraph(&["index"], temp_dir.path());
        let after_index = graph_counts(temp_dir.path());

        // The graph is still fully populated: `index` rebuilt it, it did not wipe it.
        assert_eq!(after_index.nodes, after_init.nodes);
        assert_eq!(after_index.edges, after_init.edges);

        // ...and the CLI reported the real counts, never the misleading "0 nodes".
        assert!(!out.contains("0 nodes, 0 edges"), "{out}");
        assert!(
            out.contains(&format!("{} nodes", after_init.nodes)),
            "{out}"
        );
    }

    #[test]
    fn is_idempotent_a_second_index_does_not_grow_the_graph() {
        let temp_dir = TempDir::new("codegraph-index-cmd-");

        run_codegraph(&["init", "-i"], temp_dir.path());
        run_codegraph(&["index"], temp_dir.path());
        let first = graph_counts(temp_dir.path());
        run_codegraph(&["index"], temp_dir.path());
        let second = graph_counts(temp_dir.path());

        // A clean rebuild each time: no duplicate (re-resolved) edges accumulating
        // across runs (the C# "+18 edges" symptom in the report).
        assert_eq!(second.nodes, first.nodes);
        assert_eq!(second.edges, first.edges);
    }

    #[test]
    fn quiet_path_also_rebuilds_a_populated_graph() {
        let temp_dir = TempDir::new("codegraph-index-cmd-");

        run_codegraph(&["init", "-i"], temp_dir.path());
        let after_init = graph_counts(temp_dir.path());

        run_codegraph(&["index", "--quiet"], temp_dir.path());
        let after_index = graph_counts(temp_dir.path());

        assert_eq!(after_index.nodes, after_init.nodes);
        assert_eq!(after_index.edges, after_init.edges);
    }

    #[test]
    fn sync_command_refreshes_a_new_file_through_the_incremental_sync_path() {
        let temp_dir = TempDir::new("codegraph-index-cmd-");
        run_codegraph(&["init", "-i"], temp_dir.path());

        fs::write(
            temp_dir.path().join("new_file.rs"),
            "pub fn sync_command_new_symbol() -> usize { 7 }\n",
        )
        .expect("new Rust fixture should be written");

        let out = run_codegraph(&["sync"], temp_dir.path());
        assert!(out.contains("Synced 1 changed file(s)"), "{out}");
        assert!(out.contains("1 added"), "{out}");

        let mut cg = CodeGraph::open_sync(temp_dir.path()).expect("CodeGraph should open");
        let nodes = cg.search_nodes("sync_command_new_symbol", None);
        cg.close();
        assert!(
            nodes
                .iter()
                .any(|result| result.node.name == "sync_command_new_symbol"),
            "new symbol should be searchable after CLI sync"
        );
    }

    #[test]
    fn full_index_reports_intermediate_counts_before_finishing_each_step() {
        let dir = TempDir::new("codegraph-index-batches-");
        let source = (0..300)
            .map(|i| format!("export function caller{i}() {{ return hello({i}); }}\n"))
            .collect::<String>();
        fs::write(dir.path().join("calls.ts"), source).unwrap();
        run_codegraph(&["init"], dir.path());
        let mut graph = CodeGraph::open_sync(dir.path()).unwrap();
        let mut events = Vec::new();
        let result = graph.index_all_with_progress(Default::default(), |event| events.push(event));
        graph.close();
        assert!(result.success);
        for step in [
            "Deduplicating symbols",
            "Building lookup tables",
            "Matching symbols",
            "Deduplicating edges",
            "Merging named edges",
            "Nodes",
            "Edges",
        ] {
            let counts = events
                .iter()
                .filter(|e| e.step.as_deref() == Some(step))
                .map(|e| (e.current, e.total))
                .collect::<Vec<_>>();
            assert!(counts.len() >= 3, "{step}: {counts:?}");
            let total = counts[0].1;
            assert_eq!(counts[0].0, 0);
            assert!(
                counts
                    .windows(2)
                    .all(|pair| pair[0].0 < pair[1].0 && pair[1].1 == total)
            );
            assert_eq!(counts.last(), Some(&(total, total)));
        }
        let passes = events
            .iter()
            .skip_while(|e| e.step.as_deref() != Some("ArkTS state"))
            .take_while(|e| e.total > 0)
            .collect::<Vec<_>>();
        assert!(passes.len() > 2);
        let total = passes.len() - 1;
        for (done, event) in passes.iter().enumerate() {
            assert_eq!(event.phase, "Synthesizing graph");
            assert_eq!((event.current, event.total), (done, total));
        }
        assert_eq!(passes[total].step.as_deref(), Some("Dynamic dispatch"));
    }

    #[test]
    fn full_index_reports_steps_and_counts_on_stderr() {
        let dir = TempDir::new("codegraph-index-progress-");
        for args in [&["init", "-i"][..], &["index"]] {
            let output = run_codegraph_raw(args, dir.path());
            assert!(output.status.success(), "{output:?}");
            let stderr = String::from_utf8_lossy(&output.stderr);
            for text in [
                "Parsing code",
                "Resolving references  Test links  2/2  100%",
                "Writing database  Files  2/2  100%",
                "Committing transaction",
                "Synthesizing graph  HTTP routes",
                "Synthesizing graph  Dynamic dispatch",
                "Synthesizing graph  Finalizing dynamic edges",
                "Finalizing index  Deduplicating stored edges",
                "Finalizing index  Releasing index buffers",
                "Finalizing index  Closing database",
            ] {
                assert!(stderr.contains(text), "{stderr}");
            }
            assert!(!String::from_utf8_lossy(&output.stdout).contains("Writing database"));
            let mut quiet_args = args.to_vec();
            quiet_args.push("-q");
            let quiet = run_codegraph_raw(&quiet_args, dir.path());
            assert!(
                quiet.status.success() && quiet.stderr.is_empty(),
                "{quiet:?}"
            );
        }
    }

    #[test]
    fn sync_progress_reports_incremental_work_and_quiet_suppresses_it() {
        let temp_dir = TempDir::new("codegraph-sync-progress-");
        run_codegraph(&["init", "-i"], temp_dir.path());

        fs::write(
            temp_dir.path().join("progress.rs"),
            "pub fn sync_progress_symbol() -> usize { 11 }\n",
        )
        .expect("progress fixture should be written");

        let output = run_codegraph_raw(&["sync"], temp_dir.path());
        assert!(output.status.success(), "{output:?}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("Scanning changes"), "{stderr}");
        assert!(stderr.contains("Parsing code"), "{stderr}");
        assert!(
            stderr.contains("Recording changed paths  1/1  100%"),
            "{stderr}"
        );
        assert!(stderr.contains("Saving incoming references"), "{stderr}");
        assert!(stderr.contains("Restoring incoming references"), "{stderr}");
        assert!(
            stderr.contains("Clearing changed files  1/1  100%"),
            "{stderr}"
        );
        assert!(
            stderr.contains("Resolving references  Value references"),
            "{stderr}"
        );
        assert!(stderr.contains("Writing database  Nodes  0/"), "{stderr}");
        assert!(
            stderr.contains("Synthesizing graph  Gin middleware"),
            "{stderr}"
        );
        assert!(
            stderr.contains("Finalizing index  Deduplicating stored edges"),
            "{stderr}"
        );

        fs::write(
            temp_dir.path().join("progress.rs"),
            "pub fn sync_progress_symbol() -> usize { 12 }\n",
        )
        .expect("progress fixture should be updated");
        let quiet = run_codegraph_raw(&["sync", "--quiet"], temp_dir.path());
        assert!(quiet.status.success(), "{quiet:?}");
        assert!(quiet.stdout.is_empty(), "{quiet:?}");
        assert!(quiet.stderr.is_empty(), "{quiet:?}");
    }

    #[test]
    fn explicit_uninitialized_subdir_path_is_not_promoted_to_the_parent_project() {
        let temp_dir = TempDir::new("codegraph-index-cmd-");
        fs::create_dir(temp_dir.path().join("child"))
            .expect("child fixture directory should be created");
        fs::write(
            temp_dir.path().join("child").join("child.ts"),
            "export function childOnly() { return 1; }\n",
        )
        .expect("child fixture should be written");

        run_codegraph(&["init", "-i"], temp_dir.path());

        let output = run_codegraph_raw(&["index", "child"], temp_dir.path());

        assert!(
            !output.status.success(),
            "explicit child path should not rebuild the parent project\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("RustCodeGraph not initialized"), "{stderr}");
        assert!(stderr.contains("child"), "{stderr}");
    }
}

//! Sync Module Tests
//!
//! Rust port of `__tests__/sync.test.ts`.

mod sync_module {
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Output};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    use rustcodegraph::{CodeGraph, IndexOptions};

    static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(0);

    struct TempProject {
        path: PathBuf,
    }

    impl TempProject {
        fn new(prefix: &str) -> Self {
            let unique = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("system time should be after Unix epoch")
                .as_nanos();
            let suffix = NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed);
            let path =
                std::env::temp_dir().join(format!("{prefix}-{}-{unique}", std::process::id()));
            let path = path.with_file_name(format!(
                "{}-{suffix}",
                path.file_name()
                    .and_then(|name| name.to_str())
                    .expect("temp directory name should be UTF-8")
            ));
            fs::create_dir_all(&path).unwrap_or_else(|err| {
                panic!("failed to create temp dir {}: {err}", path.display())
            });
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }

        fn src(&self) -> PathBuf {
            self.path.join("src")
        }

        fn write_src(&self, name: &str, content: &str) {
            fs::write(self.src().join(name), content)
                .unwrap_or_else(|err| panic!("failed to write src/{name}: {err}"));
        }

        fn remove_src(&self, name: &str) {
            fs::remove_file(self.src().join(name))
                .unwrap_or_else(|err| panic!("failed to remove src/{name}: {err}"));
        }
    }

    impl Drop for TempProject {
        fn drop(&mut self) {
            if self.path.exists() {
                let _ = fs::remove_dir_all(&self.path);
            }
        }
    }

    struct Fixture {
        project: TempProject,
        cg: CodeGraph,
    }

    impl Fixture {
        fn sync_functionality() -> Self {
            let project = TempProject::new("codegraph-sync-func");
            fs::create_dir_all(project.src()).expect("src directory should be created");
            project.write_src("index.ts", "export function hello() { return 'world'; }");

            let mut cg = CodeGraph::init_sync(project.path()).expect("CodeGraph should initialize");
            let _ = cg.index_all(IndexOptions::default());

            Self { project, cg }
        }

        fn git_based_sync() -> Self {
            let project = TempProject::new("codegraph-git-sync");

            git(project.path(), &["init"]);
            git(project.path(), &["config", "user.email", "test@test.com"]);
            git(project.path(), &["config", "user.name", "Test"]);

            fs::create_dir_all(project.src()).expect("src directory should be created");
            project.write_src("index.ts", "export function hello() { return 'world'; }");

            git(project.path(), &["add", "-A"]);
            git(project.path(), &["commit", "-m", "initial"]);

            let mut cg = CodeGraph::init_sync(project.path()).expect("CodeGraph should initialize");
            let _ = cg.index_all(IndexOptions::default());

            Self { project, cg }
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            self.cg.destroy();
        }
    }

    fn git(cwd: &Path, args: &[&str]) -> Output {
        let output = Command::new("git")
            .args(args)
            .current_dir(cwd)
            .output()
            .unwrap_or_else(|err| panic!("failed to run git {args:?}: {err}"));
        assert!(
            output.status.success(),
            "git {args:?} failed with status {}\nstdout:\n{}\nstderr:\n{}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        output
    }

    fn contains_path(paths: &[String], expected: &str) -> bool {
        paths.iter().any(|path| path == expected)
    }

    mod sync_functionality {
        use super::*;

        mod get_changed_files {
            use super::*;

            #[test]
            fn should_detect_added_files() {
                let fixture = Fixture::sync_functionality();
                fixture
                    .project
                    .write_src("new.ts", "export function newFunc() { return 42; }");

                let changes = fixture.cg.get_changed_files();

                assert!(contains_path(&changes.added, "src/new.ts"));
                assert_eq!(changes.modified.len(), 0);
                assert_eq!(changes.removed.len(), 0);
            }

            #[test]
            fn should_detect_modified_files() {
                let fixture = Fixture::sync_functionality();
                fixture
                    .project
                    .write_src("index.ts", "export function hello() { return 'modified'; }");

                let changes = fixture.cg.get_changed_files();

                assert_eq!(changes.added.len(), 0);
                assert!(contains_path(&changes.modified, "src/index.ts"));
                assert_eq!(changes.removed.len(), 0);
            }

            #[test]
            fn should_detect_removed_files() {
                let fixture = Fixture::sync_functionality();
                fixture.project.remove_src("index.ts");

                let changes = fixture.cg.get_changed_files();

                assert_eq!(changes.added.len(), 0);
                assert_eq!(changes.modified.len(), 0);
                assert!(contains_path(&changes.removed, "src/index.ts"));
            }
        }

        mod sync {
            use super::*;

            #[test]
            fn edit_during_parsing_is_detected_by_the_next_sync() {
                let mut fixture = Fixture::sync_functionality();
                let mut edited = false;
                let result = fixture
                    .cg
                    .index_all_with_progress(Default::default(), |event| {
                        if event.current_file.as_deref() == Some("src/index.ts") {
                            fixture
                                .project
                                .write_src("index.ts", "export function savedDuringParse() {}");
                            edited = true;
                        }
                    });
                assert!(result.success && edited);
                assert_eq!(fixture.cg.sync(Default::default()).files_modified, 1);
                assert_eq!(fixture.cg.get_nodes_by_name("savedDuringParse").len(), 1);
            }

            #[test]
            fn non_utf8_sources_do_not_block_other_changes_or_leave_stale_nodes() {
                let mut fixture = Fixture::git_based_sync();
                let src = fixture.project.src();
                fs::write(src.join("legacy.ts"), [0xff, 0xfe]).unwrap();
                fixture
                    .project
                    .write_src("next.ts", "export function next() {}");
                assert_eq!(fixture.cg.get_changed_files().added, ["src/next.ts"]);
                assert_eq!(fixture.cg.sync(Default::default()).files_added, 1);
                assert_eq!(fixture.cg.get_nodes_by_name("next").len(), 1);

                fs::write(src.join("index.ts"), [0xfe, 0xff]).unwrap();
                fixture
                    .project
                    .write_src("next.ts", "export function updated() {}");
                let result = fixture
                    .cg
                    .sync_watch_batch_with_progress(
                        &[
                            "src/index.ts".into(),
                            "src/next.ts".into(),
                            "src/legacy.ts".into(),
                        ],
                        |_| {},
                    )
                    .unwrap();
                assert_eq!(
                    (
                        result.files_checked,
                        result.files_modified,
                        result.files_removed
                    ),
                    (3, 1, 1)
                );
                assert!(fixture.cg.get_nodes_by_name("hello").is_empty());
                assert_eq!(fixture.cg.get_nodes_by_name("updated").len(), 1);
                assert!(
                    fixture
                        .cg
                        .sync(Default::default())
                        .changed_file_paths
                        .is_none()
                );
                fixture
                    .project
                    .write_src("index.ts", "export function recovered() {}");
                assert_eq!(fixture.cg.sync(Default::default()).files_added, 1);
                assert_eq!(fixture.cg.get_nodes_by_name("recovered").len(), 1);
            }

            #[test]
            fn same_size_edits_within_one_millisecond_are_detected() {
                let mut fixture = Fixture::sync_functionality();
                let path = fixture.project.src().join("index.ts");
                let save = |name: &str, nanos| {
                    fs::write(&path, format!("export function {name}() {{}}")).unwrap();
                    let time = UNIX_EPOCH + std::time::Duration::new(1_700_000_000, nanos);
                    fs::OpenOptions::new()
                        .write(true)
                        .open(&path)
                        .unwrap()
                        .set_modified(time)
                        .unwrap();
                    fs::metadata(&path).unwrap().modified().unwrap()
                };
                let first = save("before", 111_000);
                assert!(fixture.cg.index_all(Default::default()).success);
                let second = save("afterX", 611_000);
                if first == second {
                    // The filesystem itself doesn't expose sub-ms timestamps.
                    return;
                }
                assert_eq!(fixture.cg.get_changed_files().modified, ["src/index.ts"]);
                assert_eq!(
                    fixture
                        .cg
                        .try_sync(Default::default())
                        .unwrap()
                        .files_modified,
                    1
                );
                assert_eq!(fixture.cg.get_nodes_by_name("afterX").len(), 1);
                assert!(fixture.cg.get_changed_files().modified.is_empty());
            }

            #[test]
            fn restored_target_reconnects_only_live_callers_across_reopens() {
                let mut fixture = Fixture::git_based_sync();
                fixture.project.write_src(
                    "consumer.ts",
                    "import { hello } from './index';\nexport function run() { return hello(); }",
                );
                let graph = &mut fixture.cg;
                assert!(graph.index_all(Default::default()).success);
                let calls = |graph: &mut CodeGraph| {
                    let caller = graph.get_nodes_by_name("run").pop().unwrap();
                    graph
                        .get_outgoing_edges(&caller.id)
                        .into_iter()
                        .filter(|e| e.kind == rustcodegraph::EdgeKind::Calls)
                        .map(|e| graph.get_node(&e.target).unwrap().name)
                        .collect::<Vec<_>>()
                };
                assert_eq!(calls(graph), ["hello"]);
                let new_target = "// moved\nexport function hello(name?: string) { return name; }";
                fixture.project.write_src("index.ts", new_target);
                graph.try_sync(Default::default()).unwrap();
                assert_eq!(calls(graph), ["hello"]);
                for keep_call in [true, false] {
                    fixture.project.remove_src("index.ts");
                    assert_eq!(graph.try_sync(Default::default()).unwrap().files_removed, 1);
                    assert!(calls(graph).is_empty());
                    graph.close();
                    *graph = CodeGraph::open_sync(fixture.project.path()).unwrap();
                    if !keep_call {
                        fixture.project.write_src(
                            "consumer.ts",
                            "// no dependency\nexport function run() { return 0; }",
                        );
                        graph.try_sync(Default::default()).unwrap();
                    }
                    fixture.project.write_src("index.ts", new_target);
                    let result = graph
                        .sync_watch_batch_with_progress(&["src/index.ts".into()], |_| {})
                        .unwrap();
                    assert_eq!((result.files_checked, result.files_added), (1, 1));
                    if keep_call {
                        assert_eq!(calls(graph), ["hello"]);
                    } else {
                        assert!(calls(graph).is_empty());
                    }
                    let db = rusqlite::Connection::open(
                        fixture
                            .project
                            .path()
                            .join(".rustcodegraph/rustcodegraph.db"),
                    )
                    .unwrap();
                    assert_eq!(
                        db.query_row("SELECT count(*) FROM pending_incoming", [], |r| r
                            .get::<_, i64>(0))
                            .unwrap(),
                        0
                    );
                }
            }

            #[test]
            fn unchanged_callers_keep_links_when_the_target_body_or_line_changes() {
                let mut fixture = Fixture::git_based_sync();
                fixture.project.write_src(
                    "consumer.ts",
                    "import { hello } from './index';\nexport function run() { return hello(); }",
                );
                let graph = &mut fixture.cg;
                assert!(graph.index_all(Default::default()).success);
                let links = |graph: &mut CodeGraph| {
                    let mut links = Vec::new();
                    for target in graph.get_nodes_in_file("src/index.ts") {
                        for edge in graph.get_incoming_edges(&target.id) {
                            let source = graph.get_node(&edge.source).unwrap();
                            if source.file_path == "src/consumer.ts" {
                                links.push((
                                    source.name,
                                    format!("{:?}", edge.kind),
                                    target.name.clone(),
                                    edge.line,
                                    edge.column,
                                ));
                            }
                        }
                    }
                    links.sort();
                    links
                };
                let expected = links(graph);
                assert!(
                    expected.iter().any(|(from, kind, to, ..)| from == "run"
                        && kind == "Calls"
                        && to == "hello")
                );
                assert!(expected.iter().any(|(_, kind, ..)| kind == "Imports"));
                fixture
                    .project
                    .write_src("index.ts", "export function hello() { return 42; }");
                let result = graph.sync(Default::default());
                assert_eq!(result.files_modified, 1);
                assert_eq!(links(graph), expected);
                fixture.project.write_src(
                    "index.ts",
                    "// moved\nexport function hello() { return 123; }",
                );
                let result = graph
                    .sync_watch_batch_with_progress(&["src/index.ts".into()], |_| {})
                    .unwrap();
                assert_eq!((result.files_checked, result.files_modified), (1, 1));
                assert_eq!(links(graph), expected);
                assert!(graph.index_all(Default::default()).success);
                assert_eq!(links(graph), expected);

                // The caller is edited in the same batch, with its node ID unchanged.
                fixture.project.write_src(
                    "consumer.ts",
                    "import { hello } from './index';\nexport function run() { return 0; }",
                );
                fixture
                    .project
                    .write_src("index.ts", "export function hello() { return 4; }");
                assert_eq!(graph.sync(Default::default()).files_modified, 2);
                assert!(!links(graph).iter().any(|(_, kind, ..)| kind == "Calls"));
                fixture
                    .project
                    .write_src("index.ts", "export function renamed() {}");
                assert_eq!(graph.sync(Default::default()).files_modified, 1);
                assert!(!links(graph).iter().any(|(_, _, to, ..)| to == "renamed"));
            }

            #[test]
            fn should_reindex_added_files() {
                let mut fixture = Fixture::sync_functionality();
                fixture
                    .project
                    .write_src("new.ts", "export function newFunc() { return 42; }");

                let result = fixture.cg.sync(IndexOptions::default());

                assert_eq!(result.files_added, 1);
                assert_eq!(result.files_modified, 0);
                assert_eq!(result.files_removed, 0);

                let nodes = fixture.cg.search_nodes("newFunc", None);
                assert!(!nodes.is_empty());
            }

            #[test]
            fn should_reindex_modified_files() {
                let mut fixture = Fixture::sync_functionality();
                fixture.project.write_src(
                    "index.ts",
                    "export function goodbye() { return 'farewell'; }",
                );

                let result = fixture.cg.sync(IndexOptions::default());

                assert_eq!(result.files_modified, 1);

                let nodes = fixture.cg.search_nodes("goodbye", None);
                assert!(!nodes.is_empty());

                let old_nodes = fixture.cg.search_nodes("hello", None);
                assert_eq!(old_nodes.len(), 0);
            }

            #[test]
            fn should_remove_nodes_from_deleted_files() {
                let mut fixture = Fixture::sync_functionality();
                fixture.project.remove_src("index.ts");

                let result = fixture.cg.sync(IndexOptions::default());

                assert_eq!(result.files_removed, 1);

                let nodes = fixture.cg.search_nodes("hello", None);
                assert_eq!(nodes.len(), 0);
            }

            #[test]
            fn should_report_no_changes_when_nothing_changed() {
                let mut fixture = Fixture::sync_functionality();

                let result = fixture.cg.sync(IndexOptions::default());

                assert_eq!(result.files_added, 0);
                assert_eq!(result.files_modified, 0);
                assert_eq!(result.files_removed, 0);
                assert!(result.files_checked > 0);
            }

            #[test]
            fn should_not_reindex_unchanged_large_files_for_a_small_change() {
                let project = TempProject::new("codegraph-sync-large-unchanged");
                fs::create_dir_all(project.src()).expect("src directory should be created");

                let mut large = String::new();
                for idx in 0..6_000 {
                    large.push_str(&format!(
                        "pub fn large_probe_{idx}() -> usize {{ {idx} }}\n"
                    ));
                }
                project.write_src("large.rs", &large);
                project.write_src("small.ts", "export function smallProbe() { return 1; }");

                let mut cg =
                    CodeGraph::init_sync(project.path()).expect("CodeGraph should initialize");
                let _ = cg.index_all(IndexOptions::default());

                project.write_src(
                    "small.ts",
                    "export function smallProbeChanged() { return 2; }",
                );
                let result = cg.sync(IndexOptions::default());

                assert_eq!(result.files_added, 0);
                assert_eq!(result.files_modified, 1);
                assert_eq!(result.files_removed, 0);
                assert!(contains_path(
                    result.changed_file_paths.as_deref().unwrap_or(&[]),
                    "src/small.ts"
                ));
                assert!(
                    result.nodes_updated < 20,
                    "sync should update only the changed small file, got {} updated nodes",
                    result.nodes_updated
                );
                assert!(!cg.search_nodes("smallProbeChanged", None).is_empty());
                assert!(!cg.search_nodes("large_probe_5999", None).is_empty());

                cg.destroy();
            }
        }
    }

    mod git_based_sync {
        use super::*;

        #[test]
        fn should_detect_modified_files_via_git() {
            let mut fixture = Fixture::git_based_sync();
            fixture
                .project
                .write_src("index.ts", "export function hello() { return 'modified'; }");

            let result = fixture.cg.sync(IndexOptions::default());

            assert_eq!(result.files_modified, 1);
            assert!(contains_path(
                result.changed_file_paths.as_deref().unwrap_or(&[]),
                "src/index.ts"
            ));
        }

        #[test]
        fn should_detect_new_untracked_files_via_git() {
            let mut fixture = Fixture::git_based_sync();
            fixture
                .project
                .write_src("new.ts", "export function newFunc() { return 42; }");

            let result = fixture.cg.sync(IndexOptions::default());

            assert_eq!(result.files_added, 1);
            assert!(contains_path(
                result.changed_file_paths.as_deref().unwrap_or(&[]),
                "src/new.ts"
            ));

            let nodes = fixture.cg.search_nodes("newFunc", None);
            assert!(!nodes.is_empty());
        }

        #[test]
        fn should_stop_reporting_untracked_files_once_they_are_indexed_issue_206() {
            let mut fixture = Fixture::git_based_sync();
            fixture
                .project
                .write_src("new.ts", "export function newFunc() { return 42; }");

            let first = fixture.cg.sync(IndexOptions::default());
            assert_eq!(first.files_added, 1);

            assert!(!fixture.cg.search_nodes("newFunc", None).is_empty());

            let changes = fixture.cg.get_changed_files();
            assert!(!contains_path(&changes.added, "src/new.ts"));
            assert!(!contains_path(&changes.modified, "src/new.ts"));

            let second = fixture.cg.sync(IndexOptions::default());
            assert_eq!(second.files_added, 0);
            assert_eq!(second.files_modified, 0);
        }

        #[test]
        fn should_re_index_an_untracked_file_when_its_contents_change() {
            let mut fixture = Fixture::git_based_sync();
            fixture
                .project
                .write_src("new.ts", "export function newFunc() { return 42; }");
            let _ = fixture.cg.sync(IndexOptions::default());

            fixture
                .project
                .write_src("new.ts", "export function renamedFunc() { return 7; }");

            let changes = fixture.cg.get_changed_files();
            assert!(contains_path(&changes.modified, "src/new.ts"));

            let result = fixture.cg.sync(IndexOptions::default());
            assert_eq!(result.files_modified, 1);
            assert!(!fixture.cg.search_nodes("renamedFunc", None).is_empty());
            assert_eq!(fixture.cg.search_nodes("newFunc", None).len(), 0);
        }

        #[test]
        fn should_detect_deleted_files_via_git() {
            let mut fixture = Fixture::git_based_sync();
            fixture.project.remove_src("index.ts");

            let result = fixture.cg.sync(IndexOptions::default());

            assert_eq!(result.files_removed, 1);

            let nodes = fixture.cg.search_nodes("hello", None);
            assert_eq!(nodes.len(), 0);
        }

        #[test]
        fn should_skip_files_with_unsupported_extensions() {
            let mut fixture = Fixture::git_based_sync();
            fixture.project.write_src("notes.txt", "just some notes");

            let result = fixture.cg.sync(IndexOptions::default());

            assert_eq!(result.files_added, 0);
            assert_eq!(result.files_modified, 0);
        }

        #[test]
        fn should_report_no_changes_on_clean_working_tree() {
            let mut fixture = Fixture::git_based_sync();

            let result = fixture.cg.sync(IndexOptions::default());

            assert_eq!(result.files_added, 0);
            assert_eq!(result.files_modified, 0);
            assert_eq!(result.files_removed, 0);
            assert!(result.changed_file_paths.is_none());
        }
    }
}

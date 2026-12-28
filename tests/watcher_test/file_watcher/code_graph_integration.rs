use crate::common::*;

#[test]
fn dropping_a_watching_graph_releases_the_backend() {
    let _guard = TestGuard::new();
    let project = TempProject::new("codegraph-drop");
    __set_supports_recursive_watch_for_tests(Some(true));
    let closed = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&closed);
    __set_fs_watch_for_tests(Some(Arc::new(move |_| {
        Ok(Box::new(CountingWatchHandle {
            closed: Arc::clone(&count),
            error_handler: Default::default(),
        }))
    })));
    let mut graph = CodeGraph::init_sync(project.path()).unwrap();
    assert!(graph.watch(Default::default()));
    drop(graph);
    assert_eq!(closed.load(Ordering::SeqCst), 1);
}

#[test]
fn watch_restarts_after_a_runtime_failure_and_ignores_old_events() {
    let _guard = TestGuard::new();
    __set_supports_recursive_watch_for_tests(Some(true));
    let project = TempProject::new("codegraph-restart");
    let slot = Arc::new(Mutex::new(None));
    let handler = Arc::clone(&slot);
    __set_fs_watch_for_tests(Some(Arc::new(move |_| {
        Ok(Box::new(CountingWatchHandle {
            closed: Default::default(),
            error_handler: Arc::clone(&handler),
        }))
    })));
    let mut graph = CodeGraph::init_sync(project.path()).unwrap();
    let options = || CodeGraphWatchOptions {
        debounce_ms: Some(50),
        ..Default::default()
    };
    assert!(graph.watch(options()));
    let old_handler = slot.lock().unwrap().take().unwrap();
    old_handler(WatchStartError::resource_exhaustion("EMFILE"));
    wait_for(|| graph.is_watcher_degraded(), 2000, 15);
    assert!(!graph.is_watching());
    assert!(graph.watch(options()));
    assert!(graph.is_watching());
    assert!(slot.lock().unwrap().is_some());
    old_handler(WatchStartError::resource_exhaustion("late EMFILE"));
    fs::write(
        project.path().join("restored.ts"),
        "export function restored() {}",
    )
    .unwrap();
    wait_for(|| !graph.get_nodes_by_name("restored").is_empty(), 4000, 25);
    assert!(!graph.is_watcher_degraded());
    graph.close();
}

#[test]
fn should_watch_and_unwatch_via_code_graph_api() {
    let _guard = TestGuard::new();
    let project = TempProject::new("codegraph-watcher");
    let mut cg = CodeGraph::init_sync(project.path()).expect("CodeGraph init should work");
    let _ = cg.index_all(IndexOptions::default());

    assert!(!cg.is_watching());

    let started = cg.watch(CodeGraphWatchOptions {
        debounce_ms: Some(200),
        ..CodeGraphWatchOptions::default()
    });
    assert!(started);
    assert!(cg.is_watching());

    cg.unwatch();
    assert!(!cg.is_watching());
}

#[test]
fn should_stop_watching_on_close() {
    let _guard = TestGuard::new();
    let project = TempProject::new("codegraph-watcher");
    let mut cg = CodeGraph::init_sync(project.path()).expect("CodeGraph init should work");
    let _ = cg.index_all(IndexOptions::default());

    cg.watch(CodeGraphWatchOptions {
        debounce_ms: Some(200),
        ..CodeGraphWatchOptions::default()
    });
    assert!(cg.is_watching());

    cg.close();
    assert!(!cg.is_watching());
}

#[test]
fn should_auto_sync_when_files_change_while_watching_real_fs_watch_end_to_end() {
    let _guard = TestGuard::new();
    let project = TempProject::new("codegraph-watcher");
    let mut cg = CodeGraph::init_sync(project.path()).expect("CodeGraph init should work");
    let _ = cg.index_all(IndexOptions::default());
    let initial_stats = cg.get_stats();
    let initial_nodes = initial_stats.node_count;

    cg.watch(CodeGraphWatchOptions {
        debounce_ms: Some(300),
        ..CodeGraphWatchOptions::default()
    });
    thread::sleep(Duration::from_millis(100));

    fs::write(
        project.path().join("src").join("added.ts"),
        "export function added() { return 42; }",
    )
    .expect("added source file should be written");

    wait_for(
        || {
            let stats = cg.get_stats();
            stats.node_count > initial_nodes
        },
        8000,
        25,
    );

    let results = cg.search_nodes("added", None);
    assert!(!results.is_empty());

    cg.unwatch();
}

#[test]
fn module_config_watch_rebinds_unchanged_importers() {
    let _guard = TestGuard::new();
    let project = TempProject::new("rcg-watch-alias");
    for folder in ["v1", "v2"] {
        fs::create_dir_all(project.path().join(folder)).unwrap();
        fs::write(
            project.path().join(format!("{folder}/api.ts")),
            "export function executeOrder(){}",
        )
        .unwrap();
    }
    let config = project.path().join("tsconfig.json");
    fs::write(
        &config,
        r#"{"compilerOptions":{"paths":{"@api/*":["v1/*"]}}}"#,
    )
    .unwrap();
    fs::write(
        project.path().join("src/entry.ts"),
        "import {executeOrder} from '@api/api'; export function submitOrder(){executeOrder();}",
    )
    .unwrap();
    let mut cg = CodeGraph::init_sync(project.path()).unwrap();
    assert!(cg.index_all(Default::default()).success);
    assert_eq!(cg.get_file_dependencies("src/entry.ts"), ["v1/api.ts"]);
    assert!(cg.watch(CodeGraphWatchOptions {
        debounce_ms: Some(100),
        ..Default::default()
    }));
    fs::write(
        &config,
        r#"{"compilerOptions":{"paths":{"@api/*":["v2/*"]}}}"#,
    )
    .unwrap();
    wait_for(
        || cg.get_file_dependencies("src/entry.ts") == ["v2/api.ts"],
        8000,
        30,
    );
    cg.unwatch();
}

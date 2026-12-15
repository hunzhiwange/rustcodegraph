use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rustcodegraph::{CodeGraph, IndexOptions, OpenOptions};

const BIN: &str = env!("CARGO_BIN_EXE_rustcodegraph");
static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

struct Fixture {
    path: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock should be after Unix epoch")
            .as_nanos();
        let suffix = TEMP_COUNTER.fetch_add(1, Ordering::SeqCst);
        let path = std::env::temp_dir().join(format!(
            "rustcodegraph-cli-watch-{}-{unique}-{suffix}",
            std::process::id()
        ));
        fs::create_dir(&path)
            .unwrap_or_else(|err| panic!("failed to create temp dir {}: {err}", path.display()));
        fs::write(
            path.join("auth.ts"),
            "export function login(req: Request) {\n  return sessionMiddleware(req);\n}\n\n\
             export function sessionMiddleware(req: Request) {\n  return req.session.user;\n}\n",
        )
        .expect("auth fixture should be written");

        let mut cg = CodeGraph::init_sync(&path).expect("CodeGraph should initialize");
        let result = cg.index_all(IndexOptions::default());
        assert!(
            result.success,
            "index_all should succeed, errors: {:?}",
            result.errors
        );
        cg.close();

        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

struct WatchChild {
    child: Child,
    stdout_lines: Receiver<String>,
    stderr_lines: Receiver<String>,
}

impl WatchChild {
    fn spawn(path: &Path) -> Self {
        Self::spawn_with_debounce(path, 100)
    }

    fn spawn_with_debounce(path: &Path, debounce_ms: u64) -> Self {
        Self::spawn_with_options(path, debounce_ms, &[])
    }

    fn spawn_with_options(path: &Path, debounce_ms: u64, options: &[&str]) -> Self {
        let mut child = Command::new(BIN)
            .arg("watch")
            .args(options)
            .arg("--debounce-ms")
            .arg(debounce_ms.to_string())
            .arg("-p")
            .arg(path)
            .env("RUSTCODEGRAPH_NO_DAEMON", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("watch command should spawn");

        let stdout = child.stdout.take().expect("stdout should be piped");
        let stderr = child.stderr.take().expect("stderr should be piped");
        let (stdout_tx, stdout_rx) = mpsc::channel();
        let (stderr_tx, stderr_rx) = mpsc::channel();

        thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else {
                    break;
                };
                let _ = stdout_tx.send(line);
            }
        });
        thread::spawn(move || {
            for line in BufReader::new(stderr).lines() {
                let Ok(line) = line else {
                    break;
                };
                let _ = stderr_tx.send(line);
            }
        });

        Self {
            child,
            stdout_lines: stdout_rx,
            stderr_lines: stderr_rx,
        }
    }

    fn wait_for_stdout(&mut self, needle: &str, timeout_ms: u64) -> String {
        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        let mut seen = String::new();
        while Instant::now() < deadline {
            if let Ok(Some(status)) = self.child.try_wait() {
                panic!(
                    "watch command exited early with status {:?}\nstdout:\n{}\nstderr:\n{}",
                    status.code(),
                    seen,
                    self.drain_stderr()
                );
            }
            if let Ok(line) = self.stdout_lines.recv_timeout(Duration::from_millis(100)) {
                seen.push_str(&line);
                seen.push('\n');
                if line.contains(needle) {
                    return seen;
                }
            }
        }
        panic!(
            "timed out waiting for stdout containing `{needle}`\nstdout:\n{}\nstderr:\n{}",
            seen,
            self.drain_stderr()
        );
    }

    fn wait_for_progress(&self, needle: &str) {
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut seen = String::new();
        while let Ok(line) = self
            .stderr_lines
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
        {
            if line.contains(needle) {
                return;
            }
            seen.push_str(&line);
            seen.push('\n');
        }
        panic!("missing progress {needle} in {seen}");
    }

    fn drain_stderr(&self) -> String {
        let mut out = String::new();
        while let Ok(line) = self.stderr_lines.try_recv() {
            out.push_str(&line);
            out.push('\n');
        }
        out
    }
}

impl Drop for WatchChild {
    fn drop(&mut self) {
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

fn wait_for(mut predicate: impl FnMut() -> bool, timeout_ms: u64) {
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    while Instant::now() < deadline {
        if predicate() {
            return;
        }
        thread::sleep(Duration::from_millis(50));
    }
    panic!("condition not satisfied within {timeout_ms}ms");
}

#[test]
fn watch_cli_reports_pending_files_waiting_for_batch_sync() {
    let fixture = Fixture::new();
    let mut watch = WatchChild::spawn_with_debounce(fixture.path(), 4000);
    watch.wait_for_stdout("Press Ctrl-C to stop.", 10_000);

    fs::write(
        fixture.path().join("batch-pending.ts"),
        "export function batchPending() { return 42; }\n",
    )
    .expect("new source file should be written");

    let output = watch.wait_for_stdout("waiting for the next batch sync", 10_000);
    assert!(output.contains("pending file(s)"), "{output}");
    assert!(output.contains("max wait"), "{output}");
    assert!(!output.contains("Read"), "{output}");
    assert!(!output.contains("Grep"), "{output}");
}

#[test]
fn watch_cli_auto_syncs_new_files_until_interrupted() {
    let fixture = Fixture::new();
    let mut watch = WatchChild::spawn(fixture.path());
    let startup = watch.wait_for_stdout("Press Ctrl-C to stop.", 10_000);

    assert!(startup.contains("Synced 0 changed file(s)"), "{startup}");
    assert!(startup.contains("Watching"), "{startup}");
    watch.wait_for_progress("Starting watcher");
    watch.wait_for_progress("Scanning changes");
    watch.wait_for_progress("Finalizing index  Closing database");

    fs::write(
        fixture.path().join("added.ts"),
        "export function added() { return 42; }\n",
    )
    .expect("new source file should be written");

    let output = watch.wait_for_stdout("Synced 1 changed file(s)", 10_000);
    assert!(output.contains("1 added"), "{output}");
    assert!(output.contains("0 modified"), "{output}");
    assert!(output.contains("0 removed"), "{output}");
    for phase in [
        "Scanning changes",
        "Parsing code",
        "Resolving references",
        "Writing database",
        "Synthesizing graph",
        "Finalizing index  Closing database",
    ] {
        watch.wait_for_progress(phase);
    }

    wait_for(
        || {
            let Ok(mut cg) = CodeGraph::open(
                fixture.path(),
                OpenOptions {
                    sync: false,
                    read_only: true,
                },
            ) else {
                return false;
            };
            !cg.search_nodes("added", None).is_empty()
        },
        10_000,
    );
}

#[test]
fn quiet_watch_suppresses_progress_on_startup_and_later_batches() {
    let fixture = Fixture::new();
    let mut watch = WatchChild::spawn_with_options(fixture.path(), 100, &["--quiet"]);
    watch.wait_for_stdout("Press Ctrl-C to stop.", 10_000);
    fs::write(fixture.path().join("quiet.ts"), "export const quiet = 1;\n").unwrap();
    watch.wait_for_stdout("Synced 1 changed file(s)", 10_000);
    assert_eq!(watch.drain_stderr(), "");
}

#[test]
fn watch_cli_auto_syncs_removed_directories_until_interrupted() {
    let fixture = Fixture::new();
    let removed_dir = fixture.path().join("removed-feature");
    fs::create_dir(&removed_dir).expect("removed-feature directory should be created");
    fs::write(
        removed_dir.join("stale.ts"),
        "export function staleFeature() { return 1; }\n",
    )
    .expect("stale source file should be written");

    let mut cg = CodeGraph::open(
        fixture.path(),
        OpenOptions {
            sync: false,
            read_only: false,
        },
    )
    .expect("CodeGraph should open");
    let sync_result = cg.sync(IndexOptions::default());
    assert_eq!(sync_result.files_added, 1);
    assert!(!cg.search_nodes("staleFeature", None).is_empty());
    cg.close();

    let mut watch = WatchChild::spawn(fixture.path());
    watch.wait_for_stdout("Press Ctrl-C to stop.", 10_000);

    fs::remove_dir_all(&removed_dir).expect("removed-feature directory should be removed");

    let output = watch.wait_for_stdout("Synced 1 changed file(s)", 10_000);
    assert!(output.contains("0 added"), "{output}");
    assert!(output.contains("0 modified"), "{output}");
    assert!(output.contains("1 removed"), "{output}");
    watch.wait_for_progress("Clearing changed files");
    watch.wait_for_progress("Synthesizing graph");
    watch.wait_for_progress("Finalizing index  Closing database");

    wait_for(
        || {
            let Ok(mut cg) = CodeGraph::open(
                fixture.path(),
                OpenOptions {
                    sync: false,
                    read_only: true,
                },
            ) else {
                return false;
            };
            cg.search_nodes("staleFeature", None).is_empty()
        },
        10_000,
    );
}

#[test]
fn watch_cli_honors_explicit_path_from_a_different_cwd() {
    let fixture = Fixture::new();
    let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let mut child = Command::new(BIN)
        .current_dir(&repo_root)
        .args(["watch", "--debounce-ms", "100", "--path"])
        .arg(fixture.path())
        .env("RUSTCODEGRAPH_NO_DAEMON", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("watch command should spawn");

    let stdout = child.stdout.take().expect("stdout should be piped");
    let stderr = child.stderr.take().expect("stderr should be piped");
    let (stdout_tx, stdout_rx) = mpsc::channel();
    let (stderr_tx, stderr_rx) = mpsc::channel();
    thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            let Ok(line) = line else {
                break;
            };
            let _ = stdout_tx.send(line);
        }
    });
    thread::spawn(move || {
        for line in BufReader::new(stderr).lines() {
            let Ok(line) = line else {
                break;
            };
            let _ = stderr_tx.send(line);
        }
    });

    let deadline = Instant::now() + Duration::from_secs(10);
    let mut seen = String::new();
    while Instant::now() < deadline {
        if let Ok(Some(status)) = child.try_wait() {
            panic!(
                "watch command exited early with status {:?}\nstdout:\n{}\nstderr:\n{}",
                status.code(),
                seen,
                drain_receiver(&stderr_rx)
            );
        }
        if let Ok(line) = stdout_rx.recv_timeout(Duration::from_millis(100)) {
            seen.push_str(&line);
            seen.push('\n');
            if line.contains("Watching") {
                break;
            }
        }
    }

    assert!(
        seen.contains(&fixture.path().display().to_string()),
        "{seen}"
    );

    let _ = child.kill();
    let _ = child.wait();
}

fn drain_receiver(rx: &Receiver<String>) -> String {
    let mut out = String::new();
    while let Ok(line) = rx.try_recv() {
        out.push_str(&line);
        out.push('\n');
    }
    out
}

#[test]
fn watch_git_batch_checks_only_the_notified_file_and_recovers_directory_removals() {
    let fixture = Fixture::new();
    assert!(
        Command::new("git")
            .args(["init", "-q"])
            .current_dir(fixture.path())
            .status()
            .unwrap()
            .success()
    );
    let sub = fixture.path().join("sub");
    fs::create_dir(&sub).unwrap();
    fs::write(sub.join("extra.ts"), "export function extra() {}").unwrap();
    let mut watch = WatchChild::spawn(fixture.path());
    watch.wait_for_stdout("Press Ctrl-C to stop.", 10_000);
    fs::write(
        fixture.path().join("auth.ts"),
        "export function changed() {}",
    )
    .unwrap();
    watch.wait_for_stdout("1 modified", 10_000);
    watch.wait_for_progress("Checking notified files  1/1");
    fs::rename(&sub, fixture.path().join("renamed")).unwrap();
    watch.wait_for_stdout("1 removed", 10_000);
    let db =
        rusqlite::Connection::open(fixture.path().join(".rustcodegraph/rustcodegraph.db")).unwrap();
    let paths = db
        .prepare("SELECT path FROM files ORDER BY path")
        .unwrap()
        .query_map([], |row| row.get::<_, String>(0))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(paths, ["auth.ts", "renamed/extra.ts"]);

    fs::write(fixture.path().join(".gitignore"), "renamed/\n").unwrap();
    watch.wait_for_stdout("1 removed", 10_000);
    assert_eq!(
        db.query_row("SELECT count(*) FROM files", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        1
    );
}

#[test]
fn watch_batch_restores_cross_file_imports_like_a_full_rebuild() {
    let fixture = Fixture::new();
    assert!(
        Command::new("git")
            .args(["init", "-q"])
            .current_dir(fixture.path())
            .status()
            .unwrap()
            .success()
    );
    fs::write(
        fixture.path().join("main.nix"),
        "{ package = import ./pkg.nix; }",
    )
    .unwrap();
    let package = fixture.path().join("pkg.nix");
    fs::write(&package, "{}").unwrap();
    let mut graph = CodeGraph::open_sync(fixture.path()).unwrap();
    assert!(graph.index_all(Default::default()).success);
    fs::write(package, "{ updated = true; }").unwrap();
    let result = graph
        .sync_watch_batch_with_progress(&["pkg.nix".into()], |_| {})
        .unwrap();
    assert_eq!((result.files_checked, result.files_modified), (1, 1));
    let imports = || {
        let db = rusqlite::Connection::open(fixture.path().join(".rustcodegraph/rustcodegraph.db"))
            .unwrap();
        db.prepare("SELECT s.file_path,t.file_path FROM edges e JOIN nodes s ON e.source=s.id JOIN nodes t ON e.target=t.id WHERE e.kind='imports' ORDER BY 1,2").unwrap()
          .query_map([], |r| Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?))).unwrap().collect::<Result<Vec<_>,_>>().unwrap()
    };
    let incremental = imports();
    assert!(incremental.contains(&("main.nix".into(), "pkg.nix".into())));
    assert!(graph.index_all(Default::default()).success);
    assert_eq!(incremental, imports());
}

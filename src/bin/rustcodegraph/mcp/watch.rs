//! Native watcher startup (notably FSEvents) and shutdown can each block.
//! Never do either on an MCP request thread. Sessions for one canonical
//! project share a lease, but retain independent roots and response history.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex, Weak, mpsc};
use std::thread;

use rustcodegraph::CodeGraph;
use rustcodegraph::mcp::engine::parse_watch_policy_from_env;

static WATCHERS: LazyLock<Mutex<HashMap<PathBuf, Weak<ProjectWatch>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

pub(super) struct ProjectWatch {
    pub root: PathBuf,
    ready: Arc<AtomicBool>,
    // The worker holds only the receiver. Dropping the last session releases
    // it even if another project in this daemon still has active sessions.
    _lifetime: mpsc::Sender<()>,
    worker: thread::JoinHandle<()>,
}

impl ProjectWatch {
    pub fn acquire(project: &Path) -> Option<Arc<Self>> {
        Self::acquire_with(project, |path, ready, stop| {
            let mut graph = match CodeGraph::open_sync(path) {
                Ok(graph) => graph,
                Err(err) => {
                    eprintln!(
                        "[RustCodeGraph MCP] Could not open index for file watching: {}",
                        err.message()
                    );
                    return;
                }
            };
            if matches!(stop.try_recv(), Err(mpsc::TryRecvError::Empty))
                && graph.watch(parse_watch_policy_from_env())
            {
                ready.store(true, Ordering::Release);
                eprintln!(
                    "[RustCodeGraph MCP] File watcher active - graph will auto-sync on changes"
                );
                let _ = stop.recv();
            }
            graph.close();
        })
    }

    fn acquire_with(
        project: &Path,
        run: impl FnOnce(PathBuf, Arc<AtomicBool>, mpsc::Receiver<()>) + Send + 'static,
    ) -> Option<Arc<Self>> {
        let root = project.canonicalize().ok()?;
        let mut watchers = WATCHERS.lock().ok()?;
        if let Some(watch) = watchers.get(&root).and_then(Weak::upgrade)
            && !watch.finished()
        {
            return Some(watch);
        }
        watchers.retain(|_, watch| watch.strong_count() > 0);
        let (lifetime, stop) = mpsc::channel();
        let ready = Arc::new(AtomicBool::new(false));
        let started = Arc::clone(&ready);
        let path = root.clone();
        let worker = thread::Builder::new()
            .name("mcp-watch".into())
            .spawn(move || run(path, started, stop))
            .map_err(|err| eprintln!("[RustCodeGraph MCP] Could not start file watcher: {err}"))
            .ok()?;
        let watch = Arc::new(Self {
            root: root.clone(),
            ready,
            _lifetime: lifetime,
            worker,
        });
        watchers.insert(root, Arc::downgrade(&watch));
        Some(watch)
    }

    pub fn starting(&self) -> bool {
        !self.ready.load(Ordering::Acquire) && !self.finished()
    }

    pub fn finished(&self) -> bool {
        self.worker.is_finished()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn blocked_registration_is_shared_until_both_clients_close() {
        let root = std::env::temp_dir();
        let (release, gate) = mpsc::channel();
        let (done, closed) = mpsc::channel();
        let a = ProjectWatch::acquire_with(&root, move |_, ready, stop| {
            gate.recv_timeout(Duration::from_secs(3)).unwrap();
            ready.store(true, Ordering::Release);
            assert_eq!(
                stop.recv_timeout(Duration::from_secs(3)),
                Err(mpsc::RecvTimeoutError::Disconnected)
            );
            done.send(()).unwrap();
        })
        .unwrap();
        let b = ProjectWatch::acquire_with(&root.join("."), |_, _, _| panic!("duplicate watcher"))
            .unwrap();
        assert!(Arc::ptr_eq(&a, &b));
        assert!(b.starting());
        drop(a);
        release.send(()).unwrap();
        assert_eq!(
            closed.recv_timeout(Duration::from_millis(50)),
            Err(mpsc::RecvTimeoutError::Timeout)
        );
        drop(b);
        closed.recv_timeout(Duration::from_secs(3)).unwrap();
    }
}

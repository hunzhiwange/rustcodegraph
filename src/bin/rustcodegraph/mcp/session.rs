//! 每条 MCP 连接的 session 状态。
//!
//! 一个 session 既要记住项目根目录和 watcher，也要处理 MCP roots 协商、父进程
//! 监督和首次工具调用前的增量 catch-up。

use std::collections::BTreeSet;
use std::io;
use std::path::{Path, PathBuf};

use super::watch::ProjectWatch;
use rustcodegraph::mcp::daemon::is_process_alive;
use rustcodegraph::mcp::index::{parse_host_ppid, parse_ppid_poll_ms};
use rustcodegraph::mcp::ppid_watchdog::{SupervisionState, supervision_lost_reason};
use rustcodegraph::mcp::proxy::HOST_PPID_ENV;
use rustcodegraph::mcp::session::file_uri_to_path;
use serde_json::Value;

use super::handler::handle_mcp_message;
use super::wire::read_mcp_wire_message;
use crate::rustcodegraph_cli::args::resolve_project_path;
use crate::rustcodegraph_cli::storage::is_sqlite_initialized;

pub(crate) struct McpStdioSession {
    pub(super) project_root: PathBuf,
    pub(super) tool_handler: rustcodegraph::mcp::tools::ToolHandler,
    pub(super) explore_state: rustcodegraph::mcp::explore_session_state::ExploreSessionState,
    pub(super) watch_enabled: bool,
    pub(super) client_supports_roots: bool,
    pub(super) roots_attempted: bool,
    pub(super) next_server_request_id: u64,
    watcher: Option<std::sync::Arc<ProjectWatch>>,
    synced_during_startup: bool,
    // 同一项目每个 session 只主动 sync 一次，避免频繁工具调用反复扫文件系统。
    caught_up_roots: BTreeSet<PathBuf>,
}

impl McpStdioSession {
    pub(crate) fn new(project_root: PathBuf, watch_enabled: bool) -> Self {
        Self {
            project_root,
            tool_handler: rustcodegraph::mcp::tools::ToolHandler::new(true),
            explore_state: Default::default(),
            watch_enabled,
            client_supports_roots: false,
            roots_attempted: false,
            next_server_request_id: 1,
            watcher: None,
            synced_during_startup: false,
            caught_up_roots: BTreeSet::new(),
        }
    }

    pub(crate) fn capture_initialize_params(&mut self, params: Option<&Value>) {
        // rootUri/workspaceFolders 比启动 cwd 更可信；某些 host 会在 initialize 才提供真实项目根。
        self.client_supports_roots = params
            .and_then(|params| params.get("capabilities"))
            .and_then(|capabilities| capabilities.get("roots"))
            .is_some();

        if let Some(path) = explicit_initialize_path(params) {
            let root = resolve_project_path(Some(path.to_string_lossy().into_owned()));
            if root != self.project_root {
                self.stop_watcher();
                self.caught_up_roots.clear();
                self.project_root = root;
            }
        }
    }

    pub(super) fn start_watcher(&mut self) {
        if self.watcher.as_ref().is_some_and(|watch| watch.finished()) {
            self.stop_watcher();
        }
        if !self.watch_enabled
            || self.watcher.is_some()
            || rustcodegraph::sync::index::watch_disabled_reason(&self.project_root, None).is_some()
            || !default_project_active(&self.project_root)
        {
            return;
        }
        self.watcher = ProjectWatch::acquire(&self.project_root);
        if let Some(watch) = &self.watcher {
            self.caught_up_roots.remove(&watch.root);
        }
    }

    pub(crate) fn stop_watcher(&mut self) {
        self.watcher = None;
        self.synced_during_startup = false;
    }

    pub(super) fn next_roots_request_id(&mut self) -> String {
        let id = format!("roots/list:{}", self.next_server_request_id);
        self.next_server_request_id += 1;
        id
    }

    pub(super) fn catch_up_once(&mut self, project_root: &Path) {
        if !default_project_active(project_root) {
            return;
        }
        // canonicalize 失败时仍用原路径做 key；网络卷或刚删除的目录不应让工具调用失败。
        let key = project_root
            .canonicalize()
            .unwrap_or_else(|_| project_root.to_path_buf());
        if self.caught_up_roots.contains(&key) {
            return;
        }
        // An edit between initial catch-up and the watcher's first snapshot
        // produces no event. Reconcile once more after the watcher is ready.
        let starting = self
            .watcher
            .as_ref()
            .is_some_and(|watch| watch.root == key && watch.starting());
        if starting && self.synced_during_startup {
            return;
        }
        let mut graph = match rustcodegraph::CodeGraph::open_sync(&key) {
            Ok(graph) => graph,
            Err(err) => {
                eprintln!(
                    "[RustCodeGraph MCP] Could not open index for sync: {}",
                    err.message()
                );
                return;
            }
        };
        let result = graph.try_sync(rustcodegraph::IndexOptions::default());
        graph.close();
        let result = match result {
            Ok(result) => result,
            Err(err) => {
                eprintln!("[RustCodeGraph MCP] Sync failed, will retry on next tool call: {err}");
                return;
            }
        };
        if starting {
            self.synced_during_startup = true;
        } else {
            self.caught_up_roots.insert(key);
        }
        let changed = result.files_added + result.files_modified + result.files_removed;
        if changed > 0 {
            eprintln!("[RustCodeGraph MCP] Caught up {changed} file(s) changed since last run");
        }
    }
}

fn explicit_initialize_path(params: Option<&Value>) -> Option<PathBuf> {
    params
        .and_then(|params| params.get("rootUri"))
        .and_then(Value::as_str)
        .map(file_uri_to_path)
        .or_else(|| {
            params
                .and_then(|params| params.get("workspaceFolders"))
                .and_then(Value::as_array)
                .and_then(|folders| folders.first())
                .and_then(|first| first.get("uri"))
                .and_then(Value::as_str)
                .map(file_uri_to_path)
        })
}

pub(crate) fn run_mcp_stdio(project_root: PathBuf, watch_enabled: bool) -> Result<(), String> {
    let _watchdog = install_mcp_ppid_watchdog();
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut reader = io::BufReader::new(stdin.lock());
    let mut writer = stdout.lock();
    let mut session = McpStdioSession::new(project_root, watch_enabled);

    while let Some(message) = read_mcp_wire_message(&mut reader)? {
        handle_mcp_message(
            &mut session,
            &mut reader,
            &mut writer,
            message.value,
            message.wire,
        )
        .inspect_err(|_| session.stop_watcher())?;
    }
    session.stop_watcher();
    Ok(())
}

pub(crate) fn install_mcp_ppid_watchdog() -> Option<std::thread::JoinHandle<()>> {
    let original_ppid = current_parent_pid()?;
    let host_ppid = mcp_host_ppid();
    let poll_ms =
        parse_ppid_poll_ms(std::env::var("RUSTCODEGRAPH_PPID_POLL_MS").ok().as_deref()).max(1);

    // host 退出但 stdio 管道未立刻关闭时，watchdog 兜底杀掉 MCP server，避免后台进程泄漏。
    Some(std::thread::spawn(move || {
        loop {
            std::thread::sleep(std::time::Duration::from_millis(poll_ms));
            let Some(current_ppid) = current_parent_pid() else {
                continue;
            };
            let Some(reason) = supervision_lost_reason(SupervisionState {
                original_ppid,
                current_ppid,
                host_ppid,
                is_alive: is_process_alive,
                platform: None,
            }) else {
                continue;
            };

            eprintln!("[RustCodeGraph MCP] Parent process exited ({reason}); shutting down.");
            std::process::exit(0);
        }
    }))
}

fn mcp_host_ppid() -> Option<u32> {
    // proxy/daemon 模式会传入宿主 PID；单纯比较 direct parent 会被中间 shell/launcher 干扰。
    std::env::var(HOST_PPID_ENV)
        .ok()
        .and_then(|raw| parse_host_ppid(Some(&raw)))
}

#[cfg(unix)]
pub(crate) fn current_parent_pid() -> Option<u32> {
    unsafe extern "C" {
        fn getppid() -> i32;
    }

    // getppid 是只读 libc 调用；返回 1 通常意味着原父进程已退出并被 init 接管。
    let pid = unsafe { getppid() };
    (pid > 0).then_some(pid as u32)
}

#[cfg(windows)]
pub(crate) fn current_parent_pid() -> Option<u32> {
    None
}

#[cfg(all(not(unix), not(windows)))]
pub(crate) fn current_parent_pid() -> Option<u32> {
    None
}

/// A default project must pass the same path guard as an explicit tool target.
pub(super) fn default_project_active(path: &Path) -> bool {
    rustcodegraph::utils::validate_project_path(path).is_none() && is_sqlite_initialized(path)
}

impl Drop for McpStdioSession {
    fn drop(&mut self) {
        self.tool_handler.close_all();
    }
}

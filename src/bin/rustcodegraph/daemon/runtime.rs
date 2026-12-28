//! CLI daemon runtime：把多个 MCP stdio 会话复用到同一个项目级 daemon。
//!
//! 这里维护两条路径：优先把客户端消息转发给共享 daemon；如果 daemon 中途断开，
//! 当前 stdio 会话立刻退回到进程内 MCP session，避免宿主 agent 因一次 socket 故障
//! 失去 rustcodegraph 工具。

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Write};
use std::net::Shutdown;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use rustcodegraph::mcp::daemon::{
    AcquireResult, ClientPeerPids, clear_stale_daemon_lock, daemon_hello, is_process_alive,
    parse_client_hello_line, peer_is_dead, resolve_client_sweep_ms, resolve_idle_timeout_ms,
    resolve_max_idle_ms, try_acquire_daemon_lock_with_port,
};
use rustcodegraph::mcp::daemon_paths::{
    decode_lock_info, get_daemon_pid_path, get_daemon_socket_path,
};
use serde_json::Value;

use super::socket::{LocalListener, LocalStream};
use super::{TAKEOVER_MAX_RETRIES, TAKEOVER_RETRY_DELAY_MS};
use crate::rustcodegraph_cli::mcp::{
    McpStdioSession, McpWireFormat, configured_tool_reply, handle_mcp_message,
    install_mcp_ppid_watchdog, read_mcp_wire_message, write_mcp_wire_message,
};

// Keep IDs and framing only. A tool might already have performed work when a
// connection breaks, so never replay it automatically.
#[derive(Default)]
struct ProxyReplies {
    disconnected: bool,
    closing: bool,
    pending: std::collections::HashMap<Value, McpWireFormat>,
}

pub(super) fn run_proxy_session(
    root: PathBuf,
    mut daemon_stream: LocalStream,
) -> Result<(), String> {
    let _watchdog = install_mcp_ppid_watchdog();
    let replies = Arc::new(Mutex::new(ProxyReplies::default()));
    let returning = Arc::clone(&replies);
    let stream = daemon_stream
        .try_clone()
        .map_err(|err| format!("failed to clone daemon socket: {err}"))?;
    let reader_thread = thread::spawn(move || {
        let mut reader = io::BufReader::new(stream);
        let stdout = io::stdout();
        loop {
            match read_mcp_wire_message(&mut reader) {
                Ok(Some(message)) => {
                    // A server request (e.g. roots/list) can use the same id
                    // as an outstanding request in the opposite direction.
                    if message.value.get("method").is_none()
                        && let Some(id) = message.value.get("id")
                        && returning.lock().unwrap().pending.remove(id).is_none()
                    {
                        continue;
                    }
                    if write_mcp_wire_message(&mut stdout.lock(), &message.value, message.wire)
                        .is_err()
                    {
                        break;
                    }
                    let state = returning.lock().unwrap();
                    if state.closing && state.pending.is_empty() {
                        break;
                    }
                }
                Ok(None) => break,
                Err(err) => {
                    eprintln!("[RustCodeGraph MCP] Daemon socket read failed ({err}).");
                    break;
                }
            }
        }
        let (outstanding, closing) = {
            let mut state = returning.lock().unwrap();
            state.disconnected = true;
            (std::mem::take(&mut state.pending), state.closing)
        };
        if !closing {
            eprintln!(
                "[RustCodeGraph MCP] Shared daemon disconnected; serving this session in-process."
            );
        }
        for (id, wire) in outstanding {
            let reply = serde_json::json!({
                "jsonrpc": "2.0", "id": id,
                "error": {"code": -32000, "message":
                    "Shared daemon disconnected before replying. Please retry once."}
            });
            if write_mcp_wire_message(&mut stdout.lock(), &reply, wire).is_err() {
                break;
            }
        }
    });

    let stdin = io::stdin();
    let mut reader = io::BufReader::new(stdin.lock());
    let mut fallback = McpStdioSession::new(root, true);
    while let Some(message) = read_mcp_wire_message(&mut reader)? {
        if let Some(reply) = configured_tool_reply(&message.value) {
            write_mcp_wire_message(&mut io::stdout().lock(), &reply, message.wire)?;
            continue;
        }
        let method = message.value.get("method").and_then(Value::as_str);
        let id = method.and_then(|_| message.value.get("id"));
        let forward = {
            let mut state = replies.lock().unwrap();
            if state.disconnected {
                false
            } else {
                if let Some(id) = id {
                    state.pending.insert(id.clone(), message.wire);
                }
                true
            }
        };
        if forward {
            if method == Some("initialize") {
                fallback.capture_initialize_params(message.value.get("params"));
            }
            if write_mcp_wire_message(&mut daemon_stream, &message.value, message.wire).is_ok() {
                continue;
            }
            // Only serve this frame locally if the reader didn't already
            // finish it. Interrupt the reader to settle earlier requests.
            let already_answered = {
                let mut state = replies.lock().unwrap();
                state.disconnected = true;
                id.is_some_and(|id| state.pending.remove(id).is_none())
            };
            let _ = daemon_stream.shutdown(Shutdown::Both);
            if already_answered {
                continue;
            }
        }
        handle_mcp_message(
            &mut fallback,
            &mut reader,
            &mut io::stdout().lock(),
            message.value,
            message.wire,
        )?;
    }
    // EOF on stdin closes only our sending side. The daemon can still be
    // writing replies to requests accepted just before the client closed it.
    let drain = {
        let mut state = replies.lock().unwrap();
        state.closing = true;
        !state.pending.is_empty()
    };
    let _ = daemon_stream.shutdown(if drain {
        Shutdown::Write
    } else {
        Shutdown::Both
    });
    fallback.stop_watcher();
    reader_thread
        .join()
        .map_err(|_| "daemon response thread panicked".to_string())
}

struct Client {
    control: LocalStream,
    peers: Option<ClientPeerPids>,
    handling: bool,
}

struct Clients {
    connected: BTreeMap<usize, Client>,
    next_id: usize,
    // With clients, time since last activity. Without clients, time since
    // the last disconnect. Update under the same lock as the membership.
    idle_since: Instant,
}

struct RuntimeDaemonState {
    project_root: PathBuf,
    socket_path: PathBuf,
    pid_path: PathBuf,
    clients: Mutex<Clients>,
}

struct Registration {
    state: Arc<RuntimeDaemonState>,
    id: usize,
}

impl Drop for Registration {
    fn drop(&mut self) {
        self.state.remove_client(self.id);
    }
}

impl RuntimeDaemonState {
    fn new(project_root: PathBuf) -> Self {
        Self {
            socket_path: get_daemon_socket_path(&project_root),
            pid_path: get_daemon_pid_path(&project_root),
            project_root,
            clients: Mutex::new(Clients {
                connected: BTreeMap::new(),
                next_id: 1,
                idle_since: Instant::now(),
            }),
        }
    }

    fn register(self: &Arc<Self>, stream: &LocalStream) -> io::Result<Registration> {
        let control = stream.try_clone()?;
        let mut clients = self.clients.lock().unwrap();
        let id = clients.next_id;
        clients.next_id += 1;
        clients.connected.insert(
            id,
            Client {
                control,
                peers: None,
                handling: false,
            },
        );
        clients.idle_since = Instant::now();
        Ok(Registration {
            state: Arc::clone(self),
            id,
        })
    }

    fn set_client_peer(&self, id: usize, peers: ClientPeerPids) {
        if let Some(client) = self.clients.lock().unwrap().connected.get_mut(&id) {
            client.peers = Some(peers);
        }
    }

    fn remove_client(&self, id: usize) -> Option<Client> {
        let mut clients = self.clients.lock().unwrap();
        let client = clients.connected.remove(&id)?;
        if clients.connected.is_empty() {
            clients.idle_since = Instant::now();
        }
        Some(client)
    }

    fn set_handling(&self, id: usize, handling: bool) {
        let mut clients = self.clients.lock().unwrap();
        if let Some(client) = clients.connected.get_mut(&id) {
            client.handling = handling;
            clients.idle_since = Instant::now();
        }
    }

    fn idle_reason(&self, idle_ms: u64, max_idle_ms: u64) -> Option<&'static str> {
        let clients = self.clients.lock().unwrap();
        let elapsed = clients.idle_since.elapsed();
        if clients.connected.is_empty() {
            return (idle_ms > 0 && elapsed >= Duration::from_millis(idle_ms))
                .then_some("idle timeout");
        }
        (max_idle_ms > 0
            && elapsed >= Duration::from_millis(max_idle_ms)
            && !clients.connected.values().any(|client| client.handling))
        .then_some("inactivity backstop")
    }

    fn cleanup(&self, bound: bool) {
        for client in self.clients.lock().unwrap().connected.values() {
            let _ = client.control.shutdown(Shutdown::Both);
        }
        let Ok(raw) = fs::read_to_string(&self.pid_path) else {
            return;
        };
        if decode_lock_info(&raw).is_some_and(|info| info.pid == std::process::id()) {
            // Release the lock last so the next owner can't bind its socket
            // between our lock removal and unlink.
            if bound {
                cleanup_daemon_socket(&self.socket_path);
            }
            let _ = fs::remove_file(&self.pid_path);
        }
    }

    fn reap_dead_clients(&self) -> usize {
        // Process checks may invoke ps. Never stall other connections while
        // waiting for them, and close the stream to wake its blocking reader.
        let peers: Vec<_> = self
            .clients
            .lock()
            .unwrap()
            .connected
            .iter()
            .filter_map(|(&id, client)| client.peers.map(|p| (id, p)))
            .collect();
        let mut reaped = 0;
        for (id, peer) in peers {
            if peer_is_dead(peer, is_process_alive)
                && let Some(client) = self.remove_client(id)
            {
                let _ = client.control.shutdown(Shutdown::Both);
                reaped += 1;
            }
        }
        reaped
    }
}

pub(super) fn run_daemon_process(root: PathBuf) -> Result<(), String> {
    // Keep the listener open through lock acquisition so no other process
    // can take the advertised port. Losing launchers drop their listeners.
    #[cfg(windows)]
    let listener = bind_daemon_listener()?;
    #[cfg(windows)]
    let port = Some(
        listener
            .local_addr()
            .map_err(|err| format!("failed to read daemon port: {err}"))?
            .port(),
    );
    #[cfg(not(windows))]
    let port = None;
    for _ in 0..TAKEOVER_MAX_RETRIES {
        match try_acquire_daemon_lock_with_port(&root, port) {
            AcquireResult::Acquired { .. } => {
                return run_bound_daemon(
                    root,
                    #[cfg(windows)]
                    listener,
                );
            }
            AcquireResult::Taken { existing, pid_path } => {
                if existing
                    .as_ref()
                    .is_some_and(|info| info.pid > 0 && is_process_alive(info.pid))
                {
                    eprintln!(
                        "[RustCodeGraph daemon] Another daemon (pid {}) already holds the lock; exiting.",
                        existing.as_ref().map(|info| info.pid).unwrap_or(0)
                    );
                    return Ok(());
                }
                // stale lock 可能来自被 SIGKILL 的旧进程；短暂 sleep 让并发启动者重新竞争。
                let _ = clear_stale_daemon_lock(pid_path, existing.map(|info| info.pid));
                thread::sleep(Duration::from_millis(TAKEOVER_RETRY_DELAY_MS));
            }
        }
    }
    Err("could not acquire daemon lock".to_string())
}

fn run_bound_daemon(root: PathBuf, #[cfg(windows)] listener: LocalListener) -> Result<(), String> {
    let state = Arc::new(RuntimeDaemonState::new(root));
    #[cfg(not(windows))]
    let listener = match bind_daemon_listener(&state.socket_path) {
        Ok(listener) => listener,
        Err(err) => {
            state.cleanup(false);
            return Err(err);
        }
    };
    eprintln!(
        "[RustCodeGraph daemon] Listening on {} (pid {}, v{}). Idle timeout {}ms.",
        state.socket_path.display(),
        std::process::id(),
        env!("CARGO_PKG_VERSION"),
        resolve_idle_timeout_ms()
    );

    let idle_timeout_ms = resolve_idle_timeout_ms();
    let max_idle_ms = resolve_max_idle_ms();
    let sweep_ms = resolve_client_sweep_ms();
    let mut last_sweep = Instant::now();
    let result = loop {
        // Register before checking idle time, not in a thread which may
        // still be waiting to run when the previous client's timeout expires.
        let accepted = match accept_daemon_client(&listener) {
            Ok(Some(stream)) => {
                let start = state.register(&stream).and_then(|client| {
                    thread::Builder::new()
                        .name("mcp-client".into())
                        .spawn(move || handle_daemon_client(client, stream))
                });
                if let Err(err) = start {
                    eprintln!("[RustCodeGraph daemon] Could not serve client: {err}");
                }
                true
            }
            Ok(None) => false,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => break Err(format!("daemon accept failed: {err}")),
        };
        if sweep_ms > 0 && last_sweep.elapsed() >= Duration::from_millis(sweep_ms) {
            let reaped = state.reap_dead_clients();
            if reaped > 0 {
                eprintln!("[RustCodeGraph daemon] Reaped {reaped} dead client(s).");
            }
            last_sweep = Instant::now();
        }
        if !accepted {
            if let Some(reason) = state.idle_reason(idle_timeout_ms, max_idle_ms) {
                eprintln!("[RustCodeGraph daemon] Stopping after {reason}.");
                break Ok(());
            }
            thread::sleep(Duration::from_millis(25));
        }
    };
    drop(listener);
    state.cleanup(true);
    result
}

#[cfg(unix)]
fn bind_daemon_listener(socket_path: &Path) -> Result<LocalListener, String> {
    let _ = fs::remove_file(socket_path);
    if let Some(parent) = socket_path.parent() {
        fs::create_dir_all(parent)
            .map_err(|err| format!("failed to create socket dir {}: {err}", parent.display()))?;
    }
    let listener = LocalListener::bind(socket_path).map_err(|err| {
        format!(
            "failed to bind daemon socket {}: {err}",
            socket_path.display()
        )
    })?;
    listener
        .set_nonblocking(true)
        .map_err(|err| format!("failed to set daemon listener nonblocking: {err}"))?;
    // Unix domain socket 放在项目私有目录下，并收紧权限，避免同机其他用户接入会话。
    let _ = fs::set_permissions(socket_path, fs::Permissions::from_mode(0o600));
    Ok(listener)
}

#[cfg(windows)]
fn bind_daemon_listener() -> Result<LocalListener, String> {
    let addr = std::net::SocketAddrV4::new(std::net::Ipv4Addr::LOCALHOST, 0);
    let listener = LocalListener::bind(addr)
        .map_err(|err| format!("failed to bind Windows daemon loopback {addr}: {err}"))?;
    listener
        .set_nonblocking(true)
        .map_err(|err| format!("failed to set Windows daemon listener nonblocking: {err}"))?;
    Ok(listener)
}

#[cfg(all(not(unix), not(windows)))]
fn bind_daemon_listener(_socket_path: &Path) -> Result<LocalListener, String> {
    Err("local daemon sockets are not implemented on this platform".to_string())
}

#[cfg(unix)]
fn accept_daemon_client(listener: &LocalListener) -> io::Result<Option<LocalStream>> {
    match listener.accept() {
        Ok((stream, _addr)) => {
            let _ = stream.set_nonblocking(false);
            Ok(Some(stream))
        }
        Err(err) if err.kind() == io::ErrorKind::WouldBlock => Ok(None),
        Err(err) => Err(err),
    }
}

#[cfg(windows)]
fn accept_daemon_client(listener: &LocalListener) -> io::Result<Option<LocalStream>> {
    match listener.accept() {
        Ok((stream, _addr)) => {
            // Windows TCP accept 出来的 socket 会继承 listener 的 nonblocking 状态；
            // 后续 daemon client handler 用的是阻塞式读写，所以这里必须切回 blocking，
            // 否则会把正常会话误判成 WouldBlock/断开。
            let _ = stream.set_nonblocking(false);
            Ok(Some(stream))
        }
        Err(err) if err.kind() == io::ErrorKind::WouldBlock => Ok(None),
        Err(err) => Err(err),
    }
}

#[cfg(all(not(unix), not(windows)))]
fn accept_daemon_client(_listener: &LocalListener) -> io::Result<Option<LocalStream>> {
    Ok(None)
}

#[cfg(unix)]
fn cleanup_daemon_socket(socket_path: &Path) {
    let _ = fs::remove_file(socket_path);
}

#[cfg(not(unix))]
fn cleanup_daemon_socket(_socket_path: &Path) {}

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

fn handle_daemon_client(client: Registration, mut stream: LocalStream) {
    let state = &client.state;
    let client_id = client.id;
    let hello = daemon_hello(&state.socket_path);
    if let Ok(mut line) = serde_json::to_string(&hello) {
        line.push('\n');
        if stream.write_all(line.as_bytes()).is_err() {
            return;
        }
    }

    let reader_stream = match stream.try_clone() {
        Ok(stream) => stream,
        Err(_) => {
            return;
        }
    };
    let mut reader = io::BufReader::new(reader_stream);
    let mut session = McpStdioSession::new(state.project_root.clone(), true);

    loop {
        match read_mcp_wire_message(&mut reader) {
            Ok(Some(message)) => {
                // rustcodegraph_client 是代理层内部 hello，不转给 MCP handler；它只用来
                // 记录客户端/宿主 PID，方便 daemon 主循环回收失联连接。
                if message
                    .value
                    .get("rustcodegraph_client")
                    .and_then(Value::as_u64)
                    == Some(1)
                {
                    if let Some(peers) = client_peers_from_value(&message.value) {
                        state.set_client_peer(client_id, peers);
                    }
                    continue;
                }

                state.set_handling(client_id, true);
                let result = handle_mcp_message(
                    &mut session,
                    &mut reader,
                    &mut stream,
                    message.value,
                    message.wire,
                );
                state.set_handling(client_id, false);
                if result.is_err() {
                    break;
                }
            }
            Ok(None) => break,
            Err(err) => {
                eprintln!("[RustCodeGraph daemon] Client read failed ({err}).");
                break;
            }
        }
    }

    session.stop_watcher();
}

fn client_peers_from_value(value: &Value) -> Option<ClientPeerPids> {
    serde_json::to_string(value)
        .ok()
        .and_then(|line| parse_client_hello_line(&line))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::io::Read;

    #[test]
    fn registering_before_dispatch_and_active_work_prevent_idle_shutdown() {
        let state = Arc::new(RuntimeDaemonState::new(std::env::temp_dir()));
        let (stream, _peer) = LocalStream::pair().unwrap();
        let expire =
            || state.clients.lock().unwrap().idle_since = Instant::now() - Duration::from_secs(2);
        expire();
        assert_eq!(state.idle_reason(1000, 1000), Some("idle timeout"));
        let client = state.register(&stream).unwrap();
        assert_eq!(state.idle_reason(1000, 1000), None);
        state.set_handling(client.id, true);
        expire();
        assert_eq!(state.idle_reason(1000, 1000), None);
        state.set_handling(client.id, false);
        assert_eq!(state.idle_reason(1000, 1000), None);
        expire();
        assert_eq!(state.idle_reason(1000, 1000), Some("inactivity backstop"));
        drop(client);
        assert_eq!(state.idle_reason(1000, 1000), None);
    }

    #[test]
    fn reaping_a_dead_peer_wakes_its_reader_and_preserves_other_clients() {
        let state = Arc::new(RuntimeDaemonState::new(std::env::temp_dir()));
        let (mut stream, _peer) = LocalStream::pair().unwrap();
        let (mut other, mut live) = LocalStream::pair().unwrap();
        let stale = state.register(&stream).unwrap();
        let _active = state.register(&other).unwrap();
        state.set_client_peer(
            stale.id,
            ClientPeerPids {
                pid: Some(u32::MAX),
                host_pid: None,
            },
        );
        stream
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        assert_eq!(state.reap_dead_clients(), 1);
        assert_eq!(stream.read(&mut [0]).unwrap(), 0);
        drop(stale);
        assert_eq!(state.clients.lock().unwrap().connected.len(), 1);
        live.write_all(b"x").unwrap();
        assert_eq!(other.read(&mut [0]).unwrap(), 1);
    }
}

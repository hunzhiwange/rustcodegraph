//! daemon transport 的跨平台适配层。
//!
//! Unix 使用 Unix domain socket；Windows 通过项目锁文件公布系统分配的 loopback TCP 端口来承载
//! 同一套 daemon/proxy 协议，同时继续对外暴露命名管道风格的标识路径。

use std::io::{self, Read};
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

#[cfg(windows)]
use rustcodegraph::mcp::daemon_paths::daemon_loopback_addr;

#[cfg(unix)]
pub(super) type LocalStream = std::os::unix::net::UnixStream;
#[cfg(unix)]
pub(super) type LocalListener = std::os::unix::net::UnixListener;

#[cfg(unix)]
pub(super) fn detach_command(command: &mut Command) {
    use std::os::unix::process::CommandExt;
    unsafe extern "C" {
        fn setsid() -> i32;
    }
    // pre_exec 只能调用 async-signal-safe 的小块逻辑；这里仅创建新 session，
    // 让 daemon 脱离启动它的 MCP stdio 进程组。
    unsafe {
        command.pre_exec(|| {
            if setsid() < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

#[cfg(windows)]
pub(super) type LocalStream = std::net::TcpStream;
#[cfg(windows)]
pub(super) type LocalListener = std::net::TcpListener;

#[cfg(windows)]
pub(super) fn detach_command(command: &mut Command) {
    use std::os::windows::process::CommandExt;
    const DETACHED_PROCESS: u32 = 0x00000008;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x00000200;
    // Windows 没有 setsid；这两个 flag 提供相同的“不要跟随父控制台退出”语义。
    command.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
}

#[cfg(all(not(unix), not(windows)))]
pub(super) type LocalStream = std::net::TcpStream;
#[cfg(all(not(unix), not(windows)))]
pub(super) type LocalListener = std::net::TcpListener;

#[cfg(all(not(unix), not(windows)))]
pub(super) fn detach_command(_command: &mut Command) {}

#[cfg(unix)]
pub(super) fn daemon_socket_may_exist(socket_path: &Path) -> bool {
    socket_path.exists()
}

#[cfg(windows)]
pub(super) fn daemon_socket_may_exist(_socket_path: &Path) -> bool {
    // connect_local_stream checks the lock and resolves the port together.
    true
}

#[cfg(all(not(unix), not(windows)))]
pub(super) fn daemon_socket_may_exist(_socket_path: &Path) -> bool {
    false
}

#[cfg(unix)]
pub(super) fn connect_local_stream(_root: &Path, socket_path: &Path) -> io::Result<LocalStream> {
    LocalStream::connect(socket_path)
}

#[cfg(windows)]
pub(super) fn connect_local_stream(root: &Path, socket_path: &Path) -> io::Result<LocalStream> {
    use rustcodegraph::mcp::daemon::is_process_alive;
    use rustcodegraph::mcp::daemon_paths::{decode_lock_info, get_daemon_pid_path};
    use std::net::{Ipv4Addr, SocketAddrV4};

    let raw = std::fs::read_to_string(get_daemon_pid_path(root))?;
    let info = decode_lock_info(&raw)
        .filter(|info| Path::new(&info.socket_path) == socket_path && is_process_alive(info.pid))
        .ok_or(io::ErrorKind::NotFound)?;
    let addr = match info.loopback_port {
        Some(0) => return Err(io::ErrorKind::NotFound.into()),
        Some(port) => SocketAddrV4::new(Ipv4Addr::LOCALHOST, port),
        None => daemon_loopback_addr(socket_path),
    };
    LocalStream::connect(addr)
}

#[cfg(all(not(unix), not(windows)))]
pub(super) fn connect_local_stream(_root: &Path, _socket_path: &Path) -> io::Result<LocalStream> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "local daemon sockets are not implemented on this platform",
    ))
}

pub(super) fn connection_failure_is_unavailable(err: &io::Error) -> bool {
    // 这些错误都表示“共享 daemon 当前不可用”，代理可以启动或退回进程内 session。
    matches!(
        err.kind(),
        io::ErrorKind::NotFound
            | io::ErrorKind::ConnectionRefused
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::BrokenPipe
            | io::ErrorKind::Unsupported
    )
}

pub(super) fn read_limited_line(
    stream: &mut LocalStream,
    max_bytes: usize,
    timeout: Duration,
) -> Result<Option<String>, String> {
    // daemon hello 是一行 JSON；限制长度和读取时间，防止半开 socket 卡住 CLI 启动。
    let started = Instant::now();
    let mut line = Vec::new();
    let result = loop {
        let remaining = timeout.saturating_sub(started.elapsed());
        if remaining.is_zero() {
            break Ok(None);
        }
        stream
            .set_read_timeout(Some(remaining))
            .map_err(|err| format!("failed to set daemon hello timeout: {err}"))?;
        // The peer waits for the client hello before any RPC can follow.
        // Read the greeting in chunks and only reset the deadline on partial reads.
        let mut chunk = [0u8; 512];
        match stream.read(&mut chunk) {
            Ok(0) => break Ok(None),
            Ok(n) => {
                let end = chunk[..n].iter().position(|&b| b == b'\n');
                line.extend_from_slice(&chunk[..end.unwrap_or(n)]);
                if line.len() >= max_bytes {
                    break Err(format!("daemon hello exceeded {max_bytes} bytes"));
                }
                if end.is_some() {
                    break String::from_utf8(line)
                        .map(|line| Some(line.trim_end_matches('\r').to_string()))
                        .map_err(|err| format!("daemon hello was not valid UTF-8: {err}"));
                }
            }
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                break Ok(None);
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => break Err(format!("failed to read daemon hello: {err}")),
        }
    };

    stream
        .set_read_timeout(None)
        .map_err(|err| format!("failed to clear daemon hello timeout: {err}"))?;
    result
}

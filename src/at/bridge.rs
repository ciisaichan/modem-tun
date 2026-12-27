//! Cross-platform external AT control bridge (`--at-tcp` TCP server & Unix `--pty` virtual serial).
//!
//! Accepts external Hayes / ITU-T V.250 AT commands from `nc`, `telnet`, Python scripts,
//! `screen`, `minicom`, or `cu`, marshals them lock-free over `crossbeam_channel` onto the
//! main loop (Headless CLI or Dear ImGui frame loop), writes `\r\n`-terminated responses back,
//! and broadcasts asynchronous unsolicited result codes (`RING`, `CONNECT ...`, `NO CARRIER`).

use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::Path;
#[cfg(unix)]
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;
#[cfg(any(unix, test))]
use std::time::Instant;

use crossbeam_channel::{bounded, unbounded, Receiver, Sender};

use crate::engine::ModemEngine;
use crate::telemetry::LinkState;

use super::{AtMode, AtProcessor};

const MAX_AT_LINE_BYTES: usize = 512;

/// Inbound AT command received from an external TCP or Unix PTY client.
pub struct AtBridgeRequest {
    pub line: String,
    pub reply_tx: Sender<Vec<String>>,
}

/// Active external AT control bridge managing optional TCP listener and Unix virtual serial PTY.
pub struct AtBridge {
    req_rx: Receiver<AtBridgeRequest>,
    stop: Arc<AtomicBool>,
    tcp_local_addr: Option<SocketAddr>,
    tcp_clients: Arc<Mutex<Vec<Arc<Mutex<TcpStream>>>>>,
    tcp_client_threads: Arc<Mutex<Vec<JoinHandle<()>>>>,
    #[cfg(unix)]
    pty_master_fd: Option<Arc<Mutex<libc::c_int>>>,
    #[cfg(unix)]
    pty_keepalive_fd: Option<libc::c_int>,
    #[cfg(unix)]
    pty_slave_path: Option<PathBuf>,
    #[cfg(unix)]
    pty_symlink_path: Option<PathBuf>,
    last_broadcast_link: Mutex<LinkState>,
    workers: Vec<JoinHandle<()>>,
}

impl AtBridge {
    /// Start external AT control server(s) on an optional TCP address and/or Unix PTY path.
    pub fn start(tcp_addr: Option<&str>, pty_symlink: Option<&Path>) -> Result<Self, String> {
        if tcp_addr.is_none() && pty_symlink.is_none() {
            return Err("AtBridge::start requires at least one of tcp_addr or pty_symlink".into());
        }

        let (req_tx, req_rx) = unbounded::<AtBridgeRequest>();
        let stop = Arc::new(AtomicBool::new(false));
        let tcp_clients: Arc<Mutex<Vec<Arc<Mutex<TcpStream>>>>> = Arc::new(Mutex::new(Vec::new()));
        let tcp_client_threads: Arc<Mutex<Vec<JoinHandle<()>>>> = Arc::new(Mutex::new(Vec::new()));
        let mut workers = Vec::new();
        let mut tcp_local_addr = None;

        // 1. Optional cross-platform TCP AT server (`--at-tcp <ip:port>`).
        if let Some(addr_str) = tcp_addr {
            let listener = TcpListener::bind(addr_str)
                .map_err(|e| format!("Failed to bind TCP AT bridge on '{}': {}", addr_str, e))?;
            let bound = listener
                .local_addr()
                .map_err(|e| format!("Failed to query bound TCP AT bridge address: {}", e))?;
            listener
                .set_nonblocking(true)
                .map_err(|e| format!("Failed to set nonblocking TCP AT listener: {}", e))?;
            tcp_local_addr = Some(bound);

            let req_tx_c = req_tx.clone();
            let stop_c = Arc::clone(&stop);
            let clients_c = Arc::clone(&tcp_clients);
            let threads_c = Arc::clone(&tcp_client_threads);

            let handle = thread::Builder::new()
                .name("at-bridge-tcp-accept".to_string())
                .spawn(move || {
                    tcp_accept_loop(listener, req_tx_c, stop_c, clients_c, threads_c);
                })
                .map_err(|e| format!("Failed to spawn TCP AT listener thread: {}", e))?;
            workers.push(handle);
        }

        // 2. Optional Unix virtual serial PTY (`--pty <symlink_path>`).
        #[cfg(unix)]
        let (pty_master_fd, pty_keepalive_fd, pty_slave_path, pty_symlink_path) =
            if let Some(sym) = pty_symlink {
                let pty = open_unix_pty(Some(sym))?;
                let master_arc = Arc::new(Mutex::new(pty.master_fd));
                let master_raw = pty.master_fd;
                let master_write = Arc::clone(&master_arc);
                let req_tx_p = req_tx.clone();
                let stop_p = Arc::clone(&stop);

                let handle = thread::Builder::new()
                    .name("at-bridge-pty".to_string())
                    .spawn(move || {
                        unix_pty_loop(master_raw, master_write, req_tx_p, stop_p);
                    })
                    .map_err(|e| {
                        unsafe {
                            libc::close(pty.slave_keepalive_fd);
                            libc::close(pty.master_fd);
                        }
                        if let Some(ref lp) = pty.symlink_path {
                            let _ = std::fs::remove_file(lp);
                        }
                        format!("Failed to spawn PTY AT worker thread: {}", e)
                    })?;
                workers.push(handle);
                (
                    Some(master_arc),
                    Some(pty.slave_keepalive_fd),
                    Some(pty.slave_path),
                    pty.symlink_path,
                )
            } else {
                (None, None, None, None)
            };

        #[cfg(not(unix))]
        if pty_symlink.is_some() {
            stop.store(true, Ordering::SeqCst);
            for h in workers.drain(..) {
                let _ = h.join();
            }
            return Err(
                "Unix virtual serial PTY (--pty) is only supported on Unix/macOS; use --at-tcp <addr> on Windows"
                    .to_string(),
            );
        }

        Ok(Self {
            req_rx,
            stop,
            tcp_local_addr,
            tcp_clients,
            tcp_client_threads,
            #[cfg(unix)]
            pty_master_fd,
            #[cfg(unix)]
            pty_keepalive_fd,
            #[cfg(unix)]
            pty_slave_path,
            #[cfg(unix)]
            pty_symlink_path,
            last_broadcast_link: Mutex::new(LinkState::Idle),
            workers,
        })
    }

    /// Bound TCP socket address when `--at-tcp` is active.
    #[allow(dead_code)]
    pub fn tcp_addr(&self) -> Option<SocketAddr> {
        self.tcp_local_addr
    }

    /// Public path for external serial tools (`symlink` if created, otherwise raw PTY slave device).
    #[cfg(unix)]
    #[allow(dead_code)]
    pub fn pty_path(&self) -> Option<&Path> {
        self.pty_symlink_path
            .as_deref()
            .or(self.pty_slave_path.as_deref())
    }

    #[cfg(not(unix))]
    #[allow(dead_code)]
    pub fn pty_path(&self) -> Option<&Path> {
        None
    }

    /// Underlying OS PTY slave path (e.g. `/dev/ttys004` or `/dev/pts/3`).
    #[cfg(unix)]
    #[allow(dead_code)]
    pub fn pty_slave_path(&self) -> Option<&Path> {
        self.pty_slave_path.as_deref()
    }

    #[cfg(not(unix))]
    #[allow(dead_code)]
    pub fn pty_slave_path(&self) -> Option<&Path> {
        None
    }

    /// Human-readable summary of active AT control endpoints.
    pub fn summary(&self) -> String {
        let mut parts = Vec::new();
        if let Some(addr) = self.tcp_local_addr {
            parts.push(format!("TCP={}", addr));
        }
        #[cfg(unix)]
        if let Some(ref slave) = self.pty_slave_path {
            if let Some(ref sym) = self.pty_symlink_path {
                parts.push(format!("PTY={} ({})", sym.display(), slave.display()));
            } else {
                parts.push(format!("PTY={}", slave.display()));
            }
        }
        if parts.is_empty() {
            "disabled".to_string()
        } else {
            parts.join(", ")
        }
    }

    /// Non-blocking pop of one queued external AT request.
    pub fn try_poll_request(&self) -> Option<AtBridgeRequest> {
        self.req_rx.try_recv().ok()
    }

    /// Broadcast an unsolicited Hayes result line (`RING`, `CONNECT ...`, `NO CARRIER`) to all
    /// connected TCP clients and the active Unix PTY.
    pub fn broadcast_unsolicited(&self, line: &str) {
        let wire = format!("{}\r\n", line);
        let bytes = wire.as_bytes();

        if let Ok(mut clients) = self.tcp_clients.lock() {
            clients.retain(|client| {
                if let Ok(mut stream) = client.lock() {
                    stream.write_all(bytes).is_ok() && stream.flush().is_ok()
                } else {
                    false
                }
            });
        }

        #[cfg(unix)]
        if let Some(ref master_arc) = self.pty_master_fd {
            if let Ok(fd) = master_arc.lock() {
                let _ = write_nonblocking_fd(*fd, bytes, Duration::from_millis(40));
            }
        }
    }

    /// Drain all pending external AT requests, execute them against `at` & `engine`, and emit
    /// unsolicited status codes on asynchronous link transitions. Returns `true` if any request
    /// or state transition was processed.
    pub fn poll_and_execute(&self, at: &mut AtProcessor, engine: &mut ModemEngine) -> bool {
        let mut activity = false;

        while let Some(req) = self.try_poll_request() {
            activity = true;
            let trimmed = req.line.trim();
            let upper = trimmed.to_ascii_uppercase();

            // Allow external AT control clients (`AT...`, `A/`) to query or control an already-ONLINE
            // modem (e.g. headless mode) without forcing the script to send `+++` first.
            let was_online_data = at.mode == AtMode::OnlineData;
            let temp_cmd_override =
                was_online_data && (upper.starts_with("AT") || upper == "A/");
            if temp_cmd_override {
                at.mode = AtMode::OnlineCommand;
            }

            let lines = at.execute_line_capturing(trimmed, engine);

            if temp_cmd_override
                && at.mode == AtMode::OnlineCommand
                && engine.is_running()
                && engine.telemetry.snapshot().link_state == LinkState::Online
            {
                at.mode = AtMode::OnlineData;
            }

            let _ = req.reply_tx.send(lines);

            // Sync broadcast tracker to post-command state so synchronous transitions (e.g. ATDT
            // with --no-handshake or ATH) are not duplicated immediately below.
            let post_state = engine.telemetry.snapshot().link_state;
            if let Ok(mut last) = self.last_broadcast_link.lock() {
                *last = post_state;
            }
        }

        // Observe asynchronous link state transitions (e.g. handshake completing -> CONNECT or
        // remote V.42 DISC -> NO CARRIER) and push unsolicited result codes to attached clients.
        let snap = engine.telemetry.snapshot();
        let prev_opt = self.last_broadcast_link.lock().ok().map(|mut last| {
            let prev = *last;
            if prev != snap.link_state {
                *last = snap.link_state;
                Some(prev)
            } else {
                None
            }
        });

        if let Some(Some(prev)) = prev_opt {
            activity = true;
            if !at.quiet {
                match snap.link_state {
                    LinkState::Handshaking if prev == LinkState::WaitingForCall => {
                        self.broadcast_unsolicited(if at.verbose { "RING" } else { "2" });
                    }
                    LinkState::Online => {
                        let banner = if at.verbose {
                            at.format_connect_banner_for_mode(engine, &snap)
                        } else {
                            "1".to_string()
                        };
                        self.broadcast_unsolicited(&banner);
                    }
                    LinkState::NoCarrier => {
                        self.broadcast_unsolicited(if at.verbose { "NO CARRIER" } else { "3" });
                    }
                    LinkState::Idle if prev == LinkState::Online => {
                        self.broadcast_unsolicited(if at.verbose { "NO CARRIER" } else { "3" });
                    }
                    _ => {}
                }
            }
        }

        activity
    }
}

impl Drop for AtBridge {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);

        for h in self.workers.drain(..) {
            let _ = h.join();
        }

        if let Ok(mut threads) = self.tcp_client_threads.lock() {
            for h in threads.drain(..) {
                let _ = h.join();
            }
        }

        if let Ok(mut clients) = self.tcp_clients.lock() {
            clients.clear();
        }

        #[cfg(unix)]
        {
            if let Some(ref master_arc) = self.pty_master_fd {
                if let Ok(fd) = master_arc.lock() {
                    if *fd >= 0 {
                        unsafe {
                            libc::close(*fd);
                        }
                    }
                }
            }
            if let Some(slave_fd) = self.pty_keepalive_fd.take() {
                if slave_fd >= 0 {
                    unsafe {
                        libc::close(slave_fd);
                    }
                }
            }
            if let Some(ref sym) = self.pty_symlink_path {
                if let Ok(meta) = std::fs::symlink_metadata(sym) {
                    if meta.file_type().is_symlink() {
                        let _ = std::fs::remove_file(sym);
                    }
                }
            }
        }
    }
}

fn tcp_accept_loop(
    listener: TcpListener,
    req_tx: Sender<AtBridgeRequest>,
    stop: Arc<AtomicBool>,
    clients: Arc<Mutex<Vec<Arc<Mutex<TcpStream>>>>>,
    client_threads: Arc<Mutex<Vec<JoinHandle<()>>>>,
) {
    while !stop.load(Ordering::Relaxed) {
        match listener.accept() {
            Ok((stream, _peer)) => {
                let _ = stream.set_nodelay(true);
                let _ = stream.set_read_timeout(Some(Duration::from_millis(80)));
                let _ = stream.set_write_timeout(Some(Duration::from_millis(100)));
                let Ok(write_clone) = stream.try_clone() else {
                    continue;
                };
                let writer = Arc::new(Mutex::new(write_clone));
                if let Ok(mut list) = clients.lock() {
                    list.push(Arc::clone(&writer));
                }

                let req_tx_c = req_tx.clone();
                let stop_c = Arc::clone(&stop);
                let clients_c = Arc::clone(&clients);
                let writer_c = Arc::clone(&writer);

                if let Ok(h) = thread::Builder::new()
                    .name("at-bridge-tcp-client".to_string())
                    .spawn(move || {
                        tcp_client_loop(stream, writer_c, req_tx_c, stop_c, clients_c);
                    })
                {
                    if let Ok(mut ths) = client_threads.lock() {
                        ths.retain(|t| !t.is_finished());
                        ths.push(h);
                    }
                }
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(20));
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(_) => {
                thread::sleep(Duration::from_millis(40));
            }
        }
    }
}

fn tcp_client_loop(
    mut reader: TcpStream,
    writer: Arc<Mutex<TcpStream>>,
    req_tx: Sender<AtBridgeRequest>,
    stop: Arc<AtomicBool>,
    clients: Arc<Mutex<Vec<Arc<Mutex<TcpStream>>>>>,
) {
    let mut buf = [0u8; 256];
    let mut line_acc = LineAccumulator::new();

    while !stop.load(Ordering::Relaxed) {
        match reader.read(&mut buf) {
            Ok(0) => break, // EOF: client disconnected
            Ok(n) => {
                for line in line_acc.feed(&buf[..n]) {
                    let (reply_tx, reply_rx) = bounded::<Vec<String>>(1);
                    if req_tx.send(AtBridgeRequest { line, reply_tx }).is_err() {
                        break;
                    }
                    if let Ok(replies) = reply_rx.recv_timeout(Duration::from_secs(5)) {
                        if !replies.is_empty() {
                            let mut wire = String::new();
                            for r in replies {
                                wire.push_str(&r);
                                wire.push_str("\r\n");
                            }
                            if let Ok(mut w) = writer.lock() {
                                if w.write_all(wire.as_bytes()).is_err() || w.flush().is_err() {
                                    break;
                                }
                            }
                        }
                    }
                }
            }
            Err(e)
                if e.kind() == ErrorKind::WouldBlock
                    || e.kind() == ErrorKind::TimedOut
                    || e.kind() == ErrorKind::Interrupted =>
            {
                continue;
            }
            Err(_) => break,
        }
    }

    if let Ok(mut list) = clients.lock() {
        list.retain(|c| !Arc::ptr_eq(c, &writer));
    }
}

/// Byte-stream line assembler handling CR, LF, CRLF, Backspace, and Telnet IAC sequences.
struct LineAccumulator {
    buf: Vec<u8>,
    last_was_cr: bool,
    telnet_skip: u8,
}

impl LineAccumulator {
    fn new() -> Self {
        Self {
            buf: Vec::with_capacity(128),
            last_was_cr: false,
            telnet_skip: 0,
        }
    }

    fn feed(&mut self, bytes: &[u8]) -> Vec<String> {
        let mut completed = Vec::new();
        for &b in bytes {
            if self.telnet_skip > 0 {
                self.telnet_skip -= 1;
                continue;
            }
            if b == 0xFF {
                // Skip 3-byte Telnet IAC negotiation commands (IAC WILL/WONT/DO/DONT <opt>).
                self.telnet_skip = 2;
                continue;
            }
            match b {
                b'\r' => {
                    self.last_was_cr = true;
                    if !self.buf.is_empty() {
                        let s = String::from_utf8_lossy(&self.buf).trim().to_string();
                        self.buf.clear();
                        if !s.is_empty() {
                            completed.push(s);
                        }
                    }
                }
                b'\n' => {
                    if self.last_was_cr {
                        self.last_was_cr = false;
                        continue;
                    }
                    if !self.buf.is_empty() {
                        let s = String::from_utf8_lossy(&self.buf).trim().to_string();
                        self.buf.clear();
                        if !s.is_empty() {
                            completed.push(s);
                        }
                    }
                }
                0x08 | 0x7F => {
                    self.last_was_cr = false;
                    self.buf.pop();
                }
                0x00 => {
                    self.last_was_cr = false;
                }
                ch if ch >= 0x20 || ch == b'\t' => {
                    self.last_was_cr = false;
                    if self.buf.len() < MAX_AT_LINE_BYTES {
                        self.buf.push(ch);
                    }
                }
                _ => {
                    self.last_was_cr = false;
                }
            }
        }
        completed
    }
}

#[cfg(unix)]
struct UnixPty {
    master_fd: libc::c_int,
    slave_keepalive_fd: libc::c_int,
    slave_path: PathBuf,
    symlink_path: Option<PathBuf>,
}

#[cfg(unix)]
fn open_unix_pty(symlink: Option<&Path>) -> Result<UnixPty, String> {
    use std::ffi::{CStr, CString};
    use std::os::unix::ffi::OsStrExt;

    static PTSNAME_LOCK: Mutex<()> = Mutex::new(());

    let master_fd = unsafe { libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY) };
    if master_fd < 0 {
        return Err(format!(
            "posix_openpt failed: {}",
            std::io::Error::last_os_error()
        ));
    }

    let cleanup_master = |fd: libc::c_int| unsafe {
        libc::close(fd);
    };

    unsafe {
        let fd_flags = libc::fcntl(master_fd, libc::F_GETFD);
        if fd_flags >= 0 {
            let _ = libc::fcntl(master_fd, libc::F_SETFD, fd_flags | libc::FD_CLOEXEC);
        }
        let fl_flags = libc::fcntl(master_fd, libc::F_GETFL);
        if fl_flags >= 0 {
            let _ = libc::fcntl(master_fd, libc::F_SETFL, fl_flags | libc::O_NONBLOCK);
        }
    }

    if unsafe { libc::grantpt(master_fd) } != 0 {
        let err = std::io::Error::last_os_error();
        cleanup_master(master_fd);
        return Err(format!("grantpt failed: {}", err));
    }
    if unsafe { libc::unlockpt(master_fd) } != 0 {
        let err = std::io::Error::last_os_error();
        cleanup_master(master_fd);
        return Err(format!("unlockpt failed: {}", err));
    }

    let slave_path_str = {
        let _guard = PTSNAME_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let ptr = unsafe { libc::ptsname(master_fd) };
        if ptr.is_null() {
            let err = std::io::Error::last_os_error();
            cleanup_master(master_fd);
            return Err(format!("ptsname failed: {}", err));
        }
        unsafe { CStr::from_ptr(ptr) }
            .to_string_lossy()
            .into_owned()
    };
    let slave_path = PathBuf::from(&slave_path_str);

    let c_slave = CString::new(slave_path.as_os_str().as_bytes()).map_err(|_| {
        cleanup_master(master_fd);
        "Invalid PTY slave path".to_string()
    })?;
    let slave_fd = unsafe { libc::open(c_slave.as_ptr(), libc::O_RDWR | libc::O_NOCTTY) };
    if slave_fd < 0 {
        let err = std::io::Error::last_os_error();
        cleanup_master(master_fd);
        return Err(format!("open({}) failed: {}", slave_path_str, err));
    }

    unsafe {
        let fd_flags = libc::fcntl(slave_fd, libc::F_GETFD);
        if fd_flags >= 0 {
            let _ = libc::fcntl(slave_fd, libc::F_SETFD, fd_flags | libc::FD_CLOEXEC);
        }
        let mut tio: libc::termios = std::mem::zeroed();
        if libc::tcgetattr(slave_fd, &mut tio) == 0 {
            libc::cfmakeraw(&mut tio);
            let _ = libc::tcsetattr(slave_fd, libc::TCSANOW, &tio);
        }
    }

    let created_symlink = if let Some(link_path) = symlink.filter(|p| !p.as_os_str().is_empty()) {
        if let Ok(meta) = std::fs::symlink_metadata(link_path) {
            if meta.file_type().is_symlink() {
                let _ = std::fs::remove_file(link_path);
            } else {
                unsafe {
                    libc::close(slave_fd);
                    libc::close(master_fd);
                }
                return Err(format!(
                    "PTY symlink path '{}' already exists and is not a symlink",
                    link_path.display()
                ));
            }
        }
        if let Some(parent) = link_path.parent().filter(|p| !p.as_os_str().is_empty()) {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Err(e) = std::os::unix::fs::symlink(&slave_path, link_path) {
            unsafe {
                libc::close(slave_fd);
                libc::close(master_fd);
            }
            return Err(format!(
                "Failed to create PTY symlink '{}' -> '{}': {}",
                link_path.display(),
                slave_path.display(),
                e
            ));
        }
        Some(link_path.to_path_buf())
    } else {
        None
    };

    Ok(UnixPty {
        master_fd,
        slave_keepalive_fd: slave_fd,
        slave_path,
        symlink_path: created_symlink,
    })
}

#[cfg(unix)]
fn write_nonblocking_fd(fd: libc::c_int, data: &[u8], timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    let mut offset = 0usize;
    while offset < data.len() {
        let n = unsafe {
            libc::write(
                fd,
                data[offset..].as_ptr() as *const libc::c_void,
                data.len() - offset,
            )
        };
        if n > 0 {
            offset += n as usize;
        } else if n < 0 {
            let kind = std::io::Error::last_os_error().kind();
            if kind == ErrorKind::Interrupted {
                continue;
            }
            if kind == ErrorKind::WouldBlock {
                if Instant::now() >= deadline {
                    return false;
                }
                thread::sleep(Duration::from_millis(2));
                continue;
            }
            return false;
        } else {
            return false;
        }
    }
    true
}

#[cfg(unix)]
fn unix_pty_loop(
    master_fd: libc::c_int,
    master_write: Arc<Mutex<libc::c_int>>,
    req_tx: Sender<AtBridgeRequest>,
    stop: Arc<AtomicBool>,
) {
    let mut buf = [0u8; 256];
    let mut line_acc = LineAccumulator::new();

    while !stop.load(Ordering::Relaxed) {
        let mut pfd = libc::pollfd {
            fd: master_fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let pr = unsafe { libc::poll(&mut pfd, 1, 50) };
        if pr <= 0 {
            continue;
        }
        if (pfd.revents & libc::POLLIN) == 0 {
            thread::sleep(Duration::from_millis(10));
            continue;
        }

        let n = unsafe { libc::read(master_fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len()) };
        if n <= 0 {
            thread::sleep(Duration::from_millis(10));
            continue;
        }

        for line in line_acc.feed(&buf[..n as usize]) {
            let (reply_tx, reply_rx) = bounded::<Vec<String>>(1);
            if req_tx.send(AtBridgeRequest { line, reply_tx }).is_err() {
                return;
            }
            if let Ok(replies) = reply_rx.recv_timeout(Duration::from_secs(5)) {
                if !replies.is_empty() {
                    let mut wire = String::new();
                    for r in replies {
                        wire.push_str(&r);
                        wire.push_str("\r\n");
                    }
                    if let Ok(fd) = master_write.lock() {
                        let _ = write_nonblocking_fd(*fd, wire.as_bytes(), Duration::from_millis(100));
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{AppConfig, CliArgs};
    use clap::Parser;
    use std::io::{BufRead, BufReader};

    fn test_engine() -> ModemEngine {
        let cli = CliArgs::parse_from([
            "modem-tun",
            "--virtual-wire",
            "--no-tun",
            "--no-handshake",
            "--no-profile",
        ]);
        ModemEngine::new(AppConfig::from_cli(cli))
    }

    #[test]
    fn tcp_at_bridge_accepts_commands_and_emits_connect_banner() {
        let mut engine = test_engine();
        let mut at = AtProcessor::new(&engine.config.dial_number, false, 0.18);
        let bridge = AtBridge::start(Some("127.0.0.1:0"), None).expect("start TCP AT bridge");
        let addr = bridge.tcp_addr().expect("bound addr");

        let client_handle = thread::spawn(move || {
            let mut stream = TcpStream::connect(addr).expect("connect TCP AT bridge");
            stream
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());

            // 1. Manufacturer query
            stream.write_all(b"AT+GMI\r\n").unwrap();
            stream.flush().unwrap();
            let mut l1 = String::new();
            let mut l2 = String::new();
            reader.read_line(&mut l1).unwrap();
            reader.read_line(&mut l2).unwrap();
            assert!(l1.contains("ciisaichan"), "unexpected AT+GMI line1: {}", l1);
            assert_eq!(l2.trim(), "OK");

            // 2. Dial with handshake off -> synchronous CONNECT banner
            stream.write_all(b"ATDT 5551234\r\n").unwrap();
            stream.flush().unwrap();
            let mut got_connect = false;
            for _ in 0..4 {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 {
                    break;
                }
                if line.contains("CONNECT") {
                    got_connect = true;
                    break;
                }
            }
            assert!(got_connect, "expected CONNECT banner over TCP AT bridge");

            // 3. Query AT+GMM even while ONLINE!
            stream.write_all(b"AT+GMM\r\n").unwrap();
            stream.flush().unwrap();
            let mut m1 = String::new();
            let mut m2 = String::new();
            reader.read_line(&mut m1).unwrap();
            reader.read_line(&mut m2).unwrap();
            assert!(m1.contains("MODEM-TUN"), "unexpected AT+GMM: {}", m1);
            assert_eq!(m2.trim(), "OK");

            // 4. Hang up
            stream.write_all(b"ATH\r\n").unwrap();
            stream.flush().unwrap();
            let mut got_ok = false;
            for _ in 0..4 {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 {
                    break;
                }
                if line.trim() == "OK" {
                    got_ok = true;
                    break;
                }
            }
            assert!(got_ok, "expected OK after ATH");
        });

        let deadline = Instant::now() + Duration::from_secs(5);
        while !client_handle.is_finished() && Instant::now() < deadline {
            bridge.poll_and_execute(&mut at, &mut engine);
            thread::sleep(Duration::from_millis(5));
        }
        client_handle.join().expect("TCP AT client thread failed");
        engine.hang_up();
    }

    #[cfg(unix)]
    #[test]
    fn pty_bridge_opens_and_processes_at_commands() {
        let mut engine = test_engine();
        let mut at = AtProcessor::new(&engine.config.dial_number, false, 0.18);
        let sym_path = std::env::temp_dir().join(format!(
            "modem_tun_test_pty_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));

        let bridge = AtBridge::start(None, Some(&sym_path)).expect("start Unix PTY bridge");
        assert!(
            std::fs::symlink_metadata(&sym_path).is_ok(),
            "PTY symlink should exist"
        );
        let pty_target = sym_path.clone();

        let client_handle = thread::spawn(move || {
            let mut f = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(&pty_target)
                .expect("open PTY symlink");
            f.write_all(b"AT+GMM\r\n").unwrap();
            f.flush().unwrap();

            let mut reader = BufReader::new(f);
            let mut l1 = String::new();
            let mut l2 = String::new();
            reader.read_line(&mut l1).unwrap();
            reader.read_line(&mut l2).unwrap();
            assert!(
                l1.contains("MODEM-TUN"),
                "expected MODEM-TUN model string from PTY, got '{}'",
                l1
            );
            assert_eq!(l2.trim(), "OK");
        });

        let deadline = Instant::now() + Duration::from_secs(5);
        while !client_handle.is_finished() && Instant::now() < deadline {
            bridge.poll_and_execute(&mut at, &mut engine);
            thread::sleep(Duration::from_millis(5));
        }
        client_handle.join().expect("PTY AT client thread failed");
        drop(bridge);
        assert!(
            std::fs::symlink_metadata(&sym_path).is_err(),
            "PTY symlink should be removed on Drop"
        );
    }
}

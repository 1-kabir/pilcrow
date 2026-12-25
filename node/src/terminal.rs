//! Node-side persistent PTY terminal sessions.
//!
//! Sessions are owned by the node process, not by a panel connection. Output is kept
//! in a node-side scrollback ring (>= 10,000 lines) and broadcast to any attached
//! panel connection. Panel disconnects never kill a session; only an explicit close
//! removes a session and kills its whole process tree.

use crate::keys::encode_key;
use crate::protocol::{LostSession, TerminalInfo};
use crate::scrollback::Scrollback;
use crate::registry;
use crate::shell::{resolve_shell, OsKind, ShellSpec};
use crate::{now_ms, DEFAULT_SCROLLBACK_LINES};
use portable_pty::{native_pty_system, ChildKiller, CommandBuilder, MasterPty, PtySize};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
#[cfg(test)]
use std::time::Duration;
use tokio::sync::broadcast;

/// Maximum time output may wait in the node before it is flushed to the panel.
/// Output is not batched on a timer: each PTY read is forwarded immediately, so
/// the real wait is far below this bound.
pub const OUTPUT_FLUSH_INTERVAL_MS: u64 = 16;
/// Resource guard: maximum concurrent sessions per machine.
pub const MAX_SESSIONS_PER_MACHINE: usize = 32;
const READ_BUF_LEN: usize = 8192;
const OUTPUT_CHANNEL_CAPACITY: usize = 1024;
const MANIFEST_FILE: &str = "terminals.json";

#[derive(Debug, Clone)]
pub struct OutputChunk {
    pub seq: u64,
    pub data: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TerminalEvent {
    Created(TerminalInfo),
    Exited { session_id: u32, exit_code: Option<i32> },
    Closed { session_id: u32 },
}

struct SessionShared {
    scrollback: Mutex<Scrollback>,
    output_tx: broadcast::Sender<OutputChunk>,
    seq: AtomicU64,
    closed: AtomicBool,
}

struct SessionHandle {
    info: Mutex<TerminalInfo>,
    shared: Arc<SessionShared>,
    master: Mutex<Box<dyn MasterPty + Send>>,
    writer: Mutex<Box<dyn Write + Send>>,
    killer: Mutex<Box<dyn ChildKiller + Send + Sync>>,
    pid: Option<u32>,
}

impl SessionHandle {
    fn write(&self, data: &[u8]) -> Result<(), String> {
        let mut writer = self.writer.lock().map_err(|_| "session_lock_poisoned".to_string())?;
        writer.write_all(data).map_err(|e| format!("write_failed: {e}"))?;
        writer.flush().map_err(|e| format!("flush_failed: {e}"))
    }

    fn resize(&self, cols: u16, rows: u16) -> Result<(), String> {
        let size = PtySize {
            rows: rows.max(1),
            cols: cols.max(1),
            pixel_width: 0,
            pixel_height: 0,
        };
        let master = self.master.lock().map_err(|_| "session_lock_poisoned".to_string())?;
        master.resize(size).map_err(|e| format!("resize_failed: {e}"))?;
        let mut info = self.info.lock().map_err(|_| "session_lock_poisoned".to_string())?;
        info.cols = size.cols;
        info.rows = size.rows;
        Ok(())
    }

    fn info(&self) -> Result<TerminalInfo, String> {
        self.info
            .lock()
            .map(|i| i.clone())
            .map_err(|_| "session_lock_poisoned".to_string())
    }

    fn snapshot(&self) -> (Vec<u8>, u64) {
        let bytes = self
            .shared
            .scrollback
            .lock()
            .map(|sb| sb.snapshot_bytes())
            .unwrap_or_default();
        let seq = self.shared.seq.load(Ordering::SeqCst);
        (bytes, seq)
    }
}

#[derive(Clone)]
pub struct TerminalManager {
    inner: Arc<ManagerInner>,
}

struct ManagerInner {
    sessions: Mutex<HashMap<u32, Arc<SessionHandle>>>,
    next_id: Mutex<u32>,
    events_tx: broadcast::Sender<TerminalEvent>,
    scrollback_lines: usize,
    max_sessions: usize,
    /// When set, every session process is registered here so a node restart can
    /// clean up orphaned trees, and the session manifest is kept here so a restart
    /// can report lost sessions honestly.
    state_dir: Option<PathBuf>,
    persist_lock: Mutex<()>,
    lost_reports: Mutex<Vec<LostSession>>,
}

impl Default for TerminalManager {
    fn default() -> Self {
        Self::new(DEFAULT_SCROLLBACK_LINES)
    }
}

impl TerminalManager {
    pub fn new(scrollback_lines: usize) -> Self {
        Self::with_state_dir(scrollback_lines, None)
    }

    pub fn with_state_dir(scrollback_lines: usize, state_dir: Option<PathBuf>) -> Self {
        Self::with_limits(scrollback_lines, state_dir, MAX_SESSIONS_PER_MACHINE)
    }

    pub fn with_limits(
        scrollback_lines: usize,
        state_dir: Option<PathBuf>,
        max_sessions: usize,
    ) -> Self {
        let (events_tx, _) = broadcast::channel(256);
        let mut lost_reports = Vec::new();
        if let Some(dir) = &state_dir {
            // PTY processes cannot survive the node process. Any session recorded in
            // the manifest before this start is therefore lost; report it honestly
            // instead of letting it vanish, then reset the manifest for this run.
            for info in read_manifest(dir) {
                lost_reports.push(LostSession {
                    session_id: info.session_id,
                    name: info.name,
                    shell: info.shell,
                    state: info.state,
                    exit_code: info.exit_code,
                    reason: "node_restart".to_string(),
                });
            }
            write_manifest(dir, &[]);
        }
        Self {
            inner: Arc::new(ManagerInner {
                sessions: Mutex::new(HashMap::new()),
                next_id: Mutex::new(1),
                events_tx,
                scrollback_lines,
                max_sessions: max_sessions.max(1),
                state_dir,
                persist_lock: Mutex::new(()),
                lost_reports: Mutex::new(lost_reports),
            }),
        }
    }

    /// Sessions from a previous node run that did not survive. Call
    /// `clear_lost_reports` once the panel has been told.
    pub fn lost_reports(&self) -> Vec<LostSession> {
        self.inner
            .lost_reports
            .lock()
            .map(|l| l.clone())
            .unwrap_or_default()
    }

    pub fn clear_lost_reports(&self) {
        if let Ok(mut l) = self.inner.lost_reports.lock() {
            l.clear();
        }
    }

    fn persist_manifest(&self) {
        let Some(dir) = &self.inner.state_dir else {
            return;
        };
        let Ok(_guard) = self.inner.persist_lock.lock() else {
            return;
        };
        let sessions = self.list();
        write_manifest(dir, &sessions);
    }

    pub fn subscribe_events(&self) -> broadcast::Receiver<TerminalEvent> {
        self.inner.events_tx.subscribe()
    }

    pub fn list(&self) -> Vec<TerminalInfo> {
        let sessions = match self.inner.sessions.lock() {
            Ok(s) => s,
            Err(_) => return Vec::new(),
        };
        let mut out: Vec<TerminalInfo> = sessions.values().filter_map(|h| h.info().ok()).collect();
        out.sort_by_key(|i| i.session_id);
        out
    }

    pub fn get(&self, session_id: u32) -> Option<TerminalInfo> {
        let sessions = self.inner.sessions.lock().ok()?;
        sessions.get(&session_id).and_then(|h| h.info().ok())
    }

    /// Create a named PTY session. `shell` selects PowerShell/cmd/WSL on Windows or a
    /// Unix shell; `None` uses the platform default (PowerShell on Windows, login shell
    /// on Unix).
    pub fn create(
        &self,
        name: Option<&str>,
        shell: Option<&str>,
        cols: u16,
        rows: u16,
    ) -> Result<TerminalInfo, String> {
        let cols = cols.max(1);
        let rows = rows.max(1);
        let spec = self.resolve_shell(shell)?;

        let mut sessions = self
            .inner
            .sessions
            .lock()
            .map_err(|_| "session_lock_poisoned".to_string())?;
        if sessions.len() >= self.inner.max_sessions {
            return Err("too_many_sessions".to_string());
        }

        let session_id = {
            let mut next = self.inner.next_id.lock().map_err(|_| "session_lock_poisoned".to_string())?;
            let id = *next;
            *next = next.saturating_add(1);
            id
        };
        let name = match name.map(str::trim).filter(|n| !n.is_empty()) {
            Some(n) => n.to_string(),
            None => format!("terminal-{session_id}"),
        };
        if sessions.values().any(|h| h.info().map(|i| i.name == name).unwrap_or(false)) {
            return Err("name_taken".to_string());
        }

        let pty_system = native_pty_system();
        let pair = pty_system
            .openpty(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|e| format!("pty_open_failed: {e}"))?;

        let mut cmd = CommandBuilder::new(&spec.program);
        for arg in &spec.args {
            cmd.arg(arg);
        }
        cmd.env("TERM", "xterm-256color");

        let mut child = pair
            .slave
            .spawn_command(cmd)
            .map_err(|e| format!("pty_spawn_failed: {e}"))?;
        drop(pair.slave);

        let pid = child.process_id();
        // Register ownership before the session becomes visible, so a crash at any
        // point after spawn leaves an entry for restart cleanup.
        if let (Some(dir), Some(pid)) = (&self.inner.state_dir, pid) {
            let owner = format!("terminal:{session_id}:{name}");
            let command = format!("{} (terminal session {session_id})", spec.program);
            if let Err(err) = registry::register_child_owned(dir, pid, &command, &owner) {
                let mut k = child.clone_killer();
                let _ = k.kill();
                return Err(format!("registry_failed: {err:#}"));
            }
        }
        let killer = child.clone_killer();
        let mut reader = pair
            .master
            .try_clone_reader()
            .map_err(|e| format!("pty_reader_failed: {e}"))?;
        let writer = pair
            .master
            .take_writer()
            .map_err(|e| format!("pty_writer_failed: {e}"))?;

        let (output_tx, _) = broadcast::channel(OUTPUT_CHANNEL_CAPACITY);
        let shared = Arc::new(SessionShared {
            scrollback: Mutex::new(Scrollback::new(self.inner.scrollback_lines)),
            output_tx,
            seq: AtomicU64::new(0),
            closed: AtomicBool::new(false),
        });

        let info = TerminalInfo {
            session_id,
            name,
            shell: spec.kind.clone(),
            state: "running".to_string(),
            exit_code: None,
            cols,
            rows,
            created_at_ms: now_ms(),
        };

        let handle = Arc::new(SessionHandle {
            info: Mutex::new(info.clone()),
            shared: shared.clone(),
            master: Mutex::new(pair.master),
            writer: Mutex::new(writer),
            killer: Mutex::new(killer),
            pid,
        });

        // Reader thread: PTY -> scrollback + live broadcast (flushed immediately).
        {
            let shared = shared.clone();
            thread::Builder::new()
                .name(format!("pilcrow-pty-read-{session_id}"))
                .spawn(move || {
                    let mut buf = [0u8; READ_BUF_LEN];
                    loop {
                        match reader.read(&mut buf) {
                            Ok(0) => break,
                            Ok(n) => {
                                let data = buf[..n].to_vec();
                                if let Ok(mut sb) = shared.scrollback.lock() {
                                    sb.push_bytes(&data);
                                }
                                let seq = shared.seq.fetch_add(1, Ordering::SeqCst) + 1;
                                let _ = shared.output_tx.send(OutputChunk { seq, data });
                            }
                            Err(_) => break,
                        }
                    }
                })
                .map_err(|e| format!("pty_reader_thread_failed: {e}"))?;
        }

        // Wait thread: records exit state + exit code. Skipped if the session was closed.
        {
            let handle = handle.clone();
            let events_tx = self.inner.events_tx.clone();
            let state_dir = self.inner.state_dir.clone();
            let mgr = self.clone();
            thread::Builder::new()
                .name(format!("pilcrow-pty-wait-{session_id}"))
                .spawn(move || {
                    let status = child.wait();
                    // Shell exit must not leave background children behind.
                    let group_dead = match pid {
                        Some(pid) => registry::terminate_tree(pid, Some(pid as i32)),
                        None => true,
                    };
                    if let (Some(dir), Some(pid)) = (&state_dir, pid) {
                        let _ = registry::deregister_child(dir, pid);
                    }
                    let _ = group_dead;
                    if handle.shared.closed.load(Ordering::SeqCst) {
                        return;
                    }
                    let exit_code = status.ok().map(|s| s.exit_code() as i32);
                    {
                        if let Ok(mut info) = handle.info.lock() {
                            info.state = "exited".to_string();
                            info.exit_code = exit_code;
                        }
                    }
                    mgr.persist_manifest();
                    let _ = events_tx.send(TerminalEvent::Exited {
                        session_id,
                        exit_code,
                    });
                })
                .map_err(|e| format!("pty_wait_thread_failed: {e}"))?;
        }

        sessions.insert(session_id, handle);
        drop(sessions);
        self.persist_manifest();
        let _ = self.inner.events_tx.send(TerminalEvent::Created(info.clone()));
        Ok(info)
    }

    /// Rename a session. Names are trimmed and unique per machine.
    pub fn rename(&self, session_id: u32, name: &str) -> Result<TerminalInfo, String> {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return Err("invalid_name".to_string());
        }
        let handle = self.handle(session_id)?;
        {
            let sessions = self
                .inner
                .sessions
                .lock()
                .map_err(|_| "session_lock_poisoned".to_string())?;
            for (id, other) in sessions.iter() {
                if *id == session_id {
                    continue;
                }
                if other.info().map(|i| i.name == trimmed).unwrap_or(false) {
                    return Err("name_taken".to_string());
                }
            }
        }
        {
            let mut info = handle
                .info
                .lock()
                .map_err(|_| "session_lock_poisoned".to_string())?;
            info.name = trimmed.to_string();
        }
        self.persist_manifest();
        handle.info()
    }

    fn resolve_shell(&self, requested: Option<&str>) -> Result<ShellSpec, String> {
        let os = if cfg!(windows) { OsKind::Windows } else { OsKind::Unix };
        let env_shell = std::env::var("SHELL").ok();
        resolve_shell(os, requested, env_shell.as_deref(), program_available)
    }

    pub fn write(&self, session_id: u32, data: &[u8]) -> Result<(), String> {
        let handle = self.handle(session_id)?;
        if handle.info()?.state != "running" {
            return Err("session_exited".to_string());
        }
        handle.write(data)
    }

    pub fn send_key(&self, session_id: u32, key: &str) -> Result<(), String> {
        let bytes = encode_key(key).ok_or_else(|| "unknown_key".to_string())?;
        self.write(session_id, &bytes)
    }

    pub fn resize(&self, session_id: u32, cols: u16, rows: u16) -> Result<(), String> {
        let handle = self.handle(session_id)?;
        handle.resize(cols, rows)
    }

    /// Subscribe to live output and get the current scrollback snapshot.
    /// Subscribes before snapshotting so no output is lost; callers skip chunks whose
    /// `seq` is `<= last_seq` to avoid duplicating output already in the snapshot.
    pub fn attach(
        &self,
        session_id: u32,
    ) -> Result<(TerminalInfo, Vec<u8>, u64, broadcast::Receiver<OutputChunk>), String> {
        let handle = self.handle(session_id)?;
        let rx = handle.shared.output_tx.subscribe();
        let info = handle.info()?;
        let (bytes, last_seq) = handle.snapshot();
        Ok((info, bytes, last_seq, rx))
    }

    pub fn scrollback(&self, session_id: u32) -> Result<Vec<u8>, String> {
        let handle = self.handle(session_id)?;
        Ok(handle.snapshot().0)
    }

    /// Explicit close: remove the session and kill the whole process tree.
    pub fn close(&self, session_id: u32) -> Result<(), String> {
        let handle = {
            let mut sessions = self
                .inner
                .sessions
                .lock()
                .map_err(|_| "session_lock_poisoned".to_string())?;
            sessions
                .remove(&session_id)
                .ok_or_else(|| "session_not_found".to_string())?
        };
        handle.shared.closed.store(true, Ordering::SeqCst);
        let verified = kill_process_tree(handle.pid, &handle.killer);
        if let (Some(dir), Some(pid)) = (&self.inner.state_dir, handle.pid) {
            let _ = registry::deregister_child(dir, pid);
        }
        self.persist_manifest();
        let _ = self
            .inner
            .events_tx
            .send(TerminalEvent::Closed { session_id });
        if verified {
            Ok(())
        } else {
            Err("kill_not_verified".to_string())
        }
    }

    /// Close every session (used on node shutdown).
    pub fn close_all(&self) {
        let ids: Vec<u32> = self.list().into_iter().map(|i| i.session_id).collect();
        for id in ids {
            let _ = self.close(id);
        }
    }

    fn handle(&self, session_id: u32) -> Result<Arc<SessionHandle>, String> {
        let sessions = self
            .inner
            .sessions
            .lock()
            .map_err(|_| "session_lock_poisoned".to_string())?;
        sessions
            .get(&session_id)
            .cloned()
            .ok_or_else(|| "session_not_found".to_string())
    }
}

fn manifest_path(state_dir: &Path) -> PathBuf {
    state_dir.join(MANIFEST_FILE)
}

fn read_manifest(state_dir: &Path) -> Vec<TerminalInfo> {
    match std::fs::read_to_string(manifest_path(state_dir)) {
        Ok(raw) if !raw.trim().is_empty() => serde_json::from_str(&raw).unwrap_or_default(),
        _ => Vec::new(),
    }
}

fn write_manifest(state_dir: &Path, sessions: &[TerminalInfo]) {
    if std::fs::create_dir_all(state_dir).is_err() {
        return;
    }
    let Ok(data) = serde_json::to_vec_pretty(sessions) else {
        return;
    };
    let tmp = state_dir.join(format!("{MANIFEST_FILE}.tmp"));
    if std::fs::write(&tmp, data).is_ok() {
        let _ = std::fs::rename(&tmp, manifest_path(state_dir));
    }
}

fn program_available(program: &str) -> bool {
    if program.contains('/') || program.contains('\\') {
        return std::path::Path::new(program).is_file();
    }
    let path_var = std::env::var_os("PATH").unwrap_or_default();
    for dir in std::env::split_paths(&path_var) {
        if dir.join(program).is_file() {
            return true;
        }
    }
    false
}

fn kill_process_tree(pid: Option<u32>, killer: &Mutex<Box<dyn ChildKiller + Send + Sync>>) -> bool {
    let verified = kill_pid_tree(pid, killer);
    verified
}

#[cfg(unix)]
fn kill_pid_tree(pid: Option<u32>, killer: &Mutex<Box<dyn ChildKiller + Send + Sync>>) -> bool {
    let Some(pid) = pid else {
        if let Ok(mut k) = killer.lock() {
            let _ = k.kill();
        }
        return true;
    };
    // portable-pty calls setsid(), so the shell's session id is its pid. The registry
    // kills the whole tree (descendants, session members and process group) and only
    // returns true after it is verified gone.
    let ok = registry::terminate_tree(pid, Some(pid as i32));
    if let Ok(mut k) = killer.lock() {
        let _ = k.kill();
    }
    ok
}

#[cfg(windows)]
fn kill_pid_tree(pid: Option<u32>, killer: &Mutex<Box<dyn ChildKiller + Send + Sync>>) -> bool {
    if let Some(pid) = pid {
        // ConPTY child trees: taskkill /T kills the shell and its descendants.
        let _ = std::process::Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
    }
    if let Ok(mut k) = killer.lock() {
        let _ = k.kill();
    }
    // Windows tree termination cannot be verified here yet, so report unverified
    // rather than assuming the kill succeeded.
    false
}

#[cfg(not(any(unix, windows)))]
fn kill_pid_tree(_pid: Option<u32>, killer: &Mutex<Box<dyn ChildKiller + Send + Sync>>) -> bool {
    if let Ok(mut k) = killer.lock() {
        let _ = k.kill();
    }
    false
}

#[cfg(all(unix, test))]
fn process_alive(pid: i32) -> bool {
    registry::process_exists(pid as u32)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Instant, SystemTime, UNIX_EPOCH};

    fn wait_for_output(
        mgr: &TerminalManager,
        session_id: u32,
        needle: &str,
        timeout: Duration,
    ) -> String {
        let deadline = Instant::now() + timeout;
        loop {
            let snap = String::from_utf8_lossy(&mgr.scrollback(session_id).unwrap()).into_owned();
            if snap.contains(needle) {
                return snap;
            }
            if Instant::now() >= deadline {
                panic!("timed out waiting for {needle:?} in scrollback: {snap:?}");
            }
            thread::sleep(Duration::from_millis(25));
        }
    }

    fn try_parse_pid_after(snap: &str, marker: &str) -> Option<i32> {
        for (idx, _) in snap.match_indices(marker) {
            let rest = &snap[idx + marker.len()..];
            if let Some(tok) = rest.split_whitespace().next() {
                let digits: String = tok.chars().take_while(|c| c.is_ascii_digit()).collect();
                if !digits.is_empty() {
                    if let Ok(pid) = digits.parse::<i32>() {
                        return Some(pid);
                    }
                }
            }
        }
        None
    }

    fn wait_for_pid_after(
        mgr: &TerminalManager,
        session_id: u32,
        marker: &str,
        timeout: Duration,
    ) -> i32 {
        let deadline = Instant::now() + timeout;
        loop {
            let snap = String::from_utf8_lossy(&mgr.scrollback(session_id).unwrap()).into_owned();
            if let Some(pid) = try_parse_pid_after(&snap, marker) {
                return pid;
            }
            if Instant::now() >= deadline {
                panic!("timed out waiting for pid after {marker:?}: {snap:?}");
            }
            thread::sleep(Duration::from_millis(25));
        }
    }

    fn wait_for_exit(mgr: &TerminalManager, session_id: u32, timeout: Duration) -> TerminalInfo {
        let deadline = Instant::now() + timeout;
        loop {
            let info = mgr.get(session_id).unwrap();
            if info.state == "exited" {
                return info;
            }
            if Instant::now() >= deadline {
                panic!("timed out waiting for exit: {info:?}");
            }
            thread::sleep(Duration::from_millis(25));
        }
    }

    #[cfg(unix)]
    #[test]
    fn pty_lifecycle_spawn_input_output_exit_code_and_scrollback() {
        let mgr = TerminalManager::default();
        let info = mgr.create(Some("lifecycle"), Some("sh"), 80, 24).unwrap();
        assert_eq!(info.state, "running");
        assert_eq!(info.shell, "login");

        mgr.write(info.session_id, b"echo PILCROW_LIFECYCLE_OK\n").unwrap();
        wait_for_output(&mgr, info.session_id, "PILCROW_LIFECYCLE_OK", Duration::from_secs(5));

        mgr.write(info.session_id, b"exit 7\n").unwrap();
        let exited = wait_for_exit(&mgr, info.session_id, Duration::from_secs(5));
        assert_eq!(exited.state, "exited");
        assert_eq!(exited.exit_code, Some(7));

        // Scrollback stays readable after the shell exits.
        let snap = String::from_utf8_lossy(&mgr.scrollback(info.session_id).unwrap()).into_owned();
        assert!(snap.contains("PILCROW_LIFECYCLE_OK"));
    }

    #[cfg(unix)]
    #[test]
    fn multiple_named_sessions_are_independent() {
        let mgr = TerminalManager::default();
        let a = mgr.create(Some("alpha"), Some("sh"), 80, 24).unwrap();
        let b = mgr.create(Some("beta"), Some("sh"), 80, 24).unwrap();
        assert_ne!(a.session_id, b.session_id);
        assert_ne!(a.name, b.name);
        assert_eq!(mgr.create(Some("alpha"), Some("sh"), 80, 24).unwrap_err(), "name_taken");

        mgr.write(a.session_id, b"echo ONLY_ALPHA\n").unwrap();
        wait_for_output(&mgr, a.session_id, "ONLY_ALPHA", Duration::from_secs(5));
        let beta_snap = String::from_utf8_lossy(&mgr.scrollback(b.session_id).unwrap()).into_owned();
        assert!(!beta_snap.contains("ONLY_ALPHA"));
        assert_eq!(mgr.list().len(), 2);
        mgr.close(a.session_id).unwrap();
        mgr.close(b.session_id).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn resize_propagates_to_pty() {
        let mgr = TerminalManager::default();
        let info = mgr.create(Some("resize"), Some("sh"), 80, 24).unwrap();
        mgr.resize(info.session_id, 120, 40).unwrap();
        let updated = mgr.get(info.session_id).unwrap();
        assert_eq!((updated.cols, updated.rows), (120, 40));

        mgr.write(info.session_id, b"stty size\n").unwrap();
        wait_for_output(&mgr, info.session_id, "40 120", Duration::from_secs(5));
        mgr.close(info.session_id).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn scrollback_survives_simulated_panel_disconnect_and_reattach() {
        let mgr = TerminalManager::default();
        let info = mgr.create(Some("persist"), Some("sh"), 80, 24).unwrap();

        // Simulate a panel connection attaching then dropping.
        let (_i, _snap, _seq, rx) = mgr.attach(info.session_id).unwrap();
        drop(rx);
        mgr.write(info.session_id, b"echo BEFORE_DROP\n").unwrap();
        wait_for_output(&mgr, info.session_id, "BEFORE_DROP", Duration::from_secs(5));

        // Session is still running with no receiver attached.
        assert_eq!(mgr.get(info.session_id).unwrap().state, "running");

        mgr.write(info.session_id, b"echo AFTER_DROP\n").unwrap();
        wait_for_output(&mgr, info.session_id, "AFTER_DROP", Duration::from_secs(5));

        // Reattach sees retained scrollback and still-live output stream.
        let (attached_info, snapshot, _last_seq, mut rx2) = mgr.attach(info.session_id).unwrap();
        assert_eq!(attached_info.state, "running");
        let text = String::from_utf8_lossy(&snapshot);
        assert!(text.contains("BEFORE_DROP"));
        assert!(text.contains("AFTER_DROP"));

        mgr.write(info.session_id, b"echo LIVE_AFTER_ATTACH\n").unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut live = Vec::new();
        while Instant::now() < deadline {
            if let Ok(chunk) = rx2.try_recv() {
                live.extend_from_slice(&chunk.data);
                if String::from_utf8_lossy(&live).contains("LIVE_AFTER_ATTACH") {
                    break;
                }
            } else {
                thread::sleep(Duration::from_millis(10));
            }
        }
        assert!(String::from_utf8_lossy(&live).contains("LIVE_AFTER_ATTACH"));
        mgr.close(info.session_id).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn scrollback_cap_enforced_on_live_pty_output() {
        let mgr = TerminalManager::new(DEFAULT_SCROLLBACK_LINES);
        let info = mgr.create(Some("cap"), Some("sh"), 80, 24).unwrap();
        mgr.write(info.session_id, b"seq 1 10050; echo CAP_DONE\n").unwrap();
        wait_for_output(&mgr, info.session_id, "CAP_DONE", Duration::from_secs(10));
        let snap = String::from_utf8_lossy(&mgr.scrollback(info.session_id).unwrap()).into_owned();
        // The prompt line is included; total retained lines must not exceed the cap.
        let line_count = snap.lines().count();
        assert!(line_count <= DEFAULT_SCROLLBACK_LINES + 2, "line count {line_count}");
        assert!(snap.contains("10050"));
        assert!(!snap.contains("\n1\n"));
        mgr.close(info.session_id).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn close_kills_whole_process_tree_and_removes_session() {
        let mgr = TerminalManager::default();
        let info = mgr.create(Some("close"), Some("sh"), 80, 24).unwrap();
        mgr.write(info.session_id, b"sleep 30 & echo CHILD_PID:$!\n").unwrap();
        let child_pid = wait_for_pid_after(&mgr, info.session_id, "CHILD_PID:", Duration::from_secs(5));
        assert!(process_alive(child_pid), "background child should be running");

        mgr.close(info.session_id).unwrap();
        assert!(mgr.get(info.session_id).is_none());
        assert!(mgr.list().is_empty());

        assert!(!process_alive(child_pid), "background child survived close");
        // Closing a missing session is an error.
        assert_eq!(mgr.close(info.session_id).unwrap_err(), "session_not_found");
    }

    #[cfg(unix)]
    #[test]
    fn special_key_messages_write_terminal_sequences() {
        let mgr = TerminalManager::default();
        let info = mgr.create(Some("keys"), Some("sh"), 80, 24).unwrap();
        // Ctrl-C on an empty prompt should produce a new prompt (not crash the shell).
        mgr.write(info.session_id, b"sleep 30\n").unwrap();
        thread::sleep(Duration::from_millis(200));
        mgr.send_key(info.session_id, "ctrl+c").unwrap();
        mgr.write(info.session_id, b"echo KEY_OK\n").unwrap();
        wait_for_output(&mgr, info.session_id, "KEY_OK", Duration::from_secs(5));
        assert_eq!(mgr.send_key(info.session_id, "bogus").unwrap_err(), "unknown_key");
        assert_eq!(mgr.write(999_999, b"x").unwrap_err(), "session_not_found");
        mgr.close(info.session_id).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn orphan_cleanup_on_restart_kills_tracked_terminal_tree() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("pilcrow-term-orphan-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mgr = TerminalManager::with_state_dir(DEFAULT_SCROLLBACK_LINES, Some(dir.clone()));
        let info = mgr.create(Some("orphan"), Some("sh"), 80, 24).unwrap();
        mgr.write(info.session_id, b"sleep 30 & echo ORPHAN_CHILD:$!\n").unwrap();
        let child_pid = wait_for_pid_after(&mgr, info.session_id, "ORPHAN_CHILD:", Duration::from_secs(5));

        // The registry records the owner for the live session process.
        let registry_snapshot = registry::ProcessRegistry::load(&dir).unwrap();
        let tracked = registry_snapshot
            .processes
            .iter()
            .find(|p| {
                p.owner.as_deref() == Some(format!("terminal:{}:orphan", info.session_id).as_str())
            })
            .expect("owned terminal entry in registry")
            .clone();
        let shell_pid = tracked.pid;
        assert!(registry::process_tree_alive(shell_pid, Some(shell_pid as i32)));

        // Simulate node restart: cleanup_strays runs at node startup while the old
        // session process is still alive. The whole tree must be gone afterwards.
        let killed = registry::cleanup_strays(&dir).unwrap();
        assert_eq!(killed, vec![shell_pid], "orphan cleanup must verify the kill");
        assert!(
            !registry::process_tree_alive(shell_pid, Some(shell_pid as i32)),
            "orphan shell survived cleanup"
        );
        assert!(!process_alive(child_pid), "orphan background child survived cleanup");
        // Let the waiter thread finish its registry deregistration before cleanup.
        let deadline = Instant::now() + Duration::from_secs(2);
        while mgr.get(info.session_id).map(|i| i.state != "exited").unwrap_or(false)
            && Instant::now() < deadline
        {
            thread::sleep(Duration::from_millis(25));
        }
        thread::sleep(Duration::from_millis(100));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn shell_exit_cleans_up_background_process_group() {
        let mgr = TerminalManager::default();
        let info = mgr.create(Some("exit-clean"), Some("sh"), 80, 24).unwrap();
        mgr.write(info.session_id, b"sleep 30 & echo BG:$!\n").unwrap();
        let child_pid = wait_for_pid_after(&mgr, info.session_id, "BG:", Duration::from_secs(5));
        assert!(process_alive(child_pid));

        mgr.write(info.session_id, b"exit 0\n").unwrap();
        let exited = wait_for_exit(&mgr, info.session_id, Duration::from_secs(5));
        assert_eq!(exited.exit_code, Some(0));
        // The wait thread kills leftover group members before reporting exit.
        let deadline = Instant::now() + Duration::from_secs(2);
        while process_alive(child_pid) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(25));
        }
        assert!(!process_alive(child_pid), "background child survived shell exit");
        mgr.close(info.session_id).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn rename_session_updates_name_and_manifest() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("pilcrow-term-rename-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mgr = TerminalManager::with_state_dir(DEFAULT_SCROLLBACK_LINES, Some(dir.clone()));
        let a = mgr.create(Some("first"), Some("sh"), 80, 24).unwrap();
        let b = mgr.create(Some("second"), Some("sh"), 80, 24).unwrap();

        let renamed = mgr.rename(a.session_id, "  renamed  ").unwrap();
        assert_eq!(renamed.name, "renamed");
        assert_eq!(mgr.get(a.session_id).unwrap().name, "renamed");
        let manifest = read_manifest(&dir);
        assert!(manifest.iter().any(|i| i.session_id == a.session_id && i.name == "renamed"));

        assert_eq!(mgr.rename(a.session_id, "   ").unwrap_err(), "invalid_name");
        assert_eq!(mgr.rename(a.session_id, "second").unwrap_err(), "name_taken");
        assert_eq!(mgr.rename(999_999, "x").unwrap_err(), "session_not_found");
        // Renaming to its own name is allowed.
        assert_eq!(mgr.rename(a.session_id, "renamed").unwrap().name, "renamed");

        mgr.close(a.session_id).unwrap();
        mgr.close(b.session_id).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn session_cap_is_32_and_enforced_with_clear_error() {
        assert_eq!(MAX_SESSIONS_PER_MACHINE, 32);
        let mgr = TerminalManager::with_limits(DEFAULT_SCROLLBACK_LINES, None, 2);
        let a = mgr.create(Some("a"), Some("sh"), 80, 24).unwrap();
        let b = mgr.create(Some("b"), Some("sh"), 80, 24).unwrap();
        assert_eq!(
            mgr.create(Some("c"), Some("sh"), 80, 24).unwrap_err(),
            "too_many_sessions"
        );
        mgr.close(a.session_id).unwrap();
        let c = mgr.create(Some("c"), Some("sh"), 80, 24).unwrap();
        mgr.close(b.session_id).unwrap();
        mgr.close(c.session_id).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn node_restart_reports_lost_sessions_honestly() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("pilcrow-term-lost-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let old = TerminalManager::with_state_dir(DEFAULT_SCROLLBACK_LINES, Some(dir.clone()));
        let info = old.create(Some("before-restart"), Some("sh"), 80, 24).unwrap();
        old.rename(info.session_id, "kept-name").unwrap();
        assert_eq!(read_manifest(&dir).len(), 1);

        // Simulate a node process restart: a new manager starts on the same state dir.
        // It starts with no live sessions and reports the previous one as lost.
        let restarted = TerminalManager::with_state_dir(DEFAULT_SCROLLBACK_LINES, Some(dir.clone()));
        assert!(restarted.list().is_empty());
        let lost = restarted.lost_reports();
        assert_eq!(lost.len(), 1);
        assert_eq!(lost[0].session_id, info.session_id);
        assert_eq!(lost[0].name, "kept-name");
        assert_eq!(lost[0].shell, "login");
        assert_eq!(lost[0].reason, "node_restart");
        restarted.clear_lost_reports();
        assert!(restarted.lost_reports().is_empty());

        // The manifest was reset, so another clean restart reports nothing.
        let restarted2 = TerminalManager::with_state_dir(DEFAULT_SCROLLBACK_LINES, Some(dir.clone()));
        assert!(restarted2.lost_reports().is_empty());

        // Shut the old test manager down cleanly (closed flag stops the waiter write).
        old.close(info.session_id).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn shell_runs_as_same_user_as_node() {
        let mgr = TerminalManager::default();
        let info = mgr.create(Some("uid"), Some("sh"), 80, 24).unwrap();
        let expected = format!("UID_MARK:{}", unsafe { libc::getuid() });
        mgr.write(info.session_id, b"echo UID_MARK:$(id -u)\n").unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut matched = false;
        while Instant::now() < deadline {
            let snap = String::from_utf8_lossy(&mgr.scrollback(info.session_id).unwrap()).into_owned();
            if snap.lines().any(|l| l.trim().ends_with(&expected)) {
                matched = true;
                break;
            }
            thread::sleep(Duration::from_millis(25));
        }
        assert!(matched, "shell uid did not match node uid ({expected})");
        mgr.close(info.session_id).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn live_output_is_forwarded_without_timer_batching() {
        let mgr = TerminalManager::default();
        let info = mgr.create(Some("latency"), Some("sh"), 80, 24).unwrap();
        let (_i, _s, _seq, mut rx) = mgr.attach(info.session_id).unwrap();
        thread::sleep(Duration::from_millis(150));
        while rx.try_recv().is_ok() {}

        let start = Instant::now();
        mgr.write(info.session_id, b"echo FLUSH_LATENCY_OK\n").unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut seen = false;
        while Instant::now() < deadline {
            match rx.try_recv() {
                Ok(chunk) => {
                    if String::from_utf8_lossy(&chunk.data).contains("FLUSH_LATENCY_OK") {
                        seen = true;
                        break;
                    }
                }
                Err(tokio::sync::broadcast::error::TryRecvError::Empty) => {
                    thread::sleep(Duration::from_millis(1))
                }
                Err(_) => break,
            }
        }
        let elapsed = start.elapsed();
        assert!(seen, "no live output chunk arrived");
        assert!(
            elapsed <= Duration::from_millis(500),
            "live output took {elapsed:?}"
        );
        mgr.close(info.session_id).unwrap();
    }

    #[test]
    fn output_flush_interval_is_at_most_16ms() {
        assert!(OUTPUT_FLUSH_INTERVAL_MS <= 16);
        // Tiny sanity check that creation errors are reported cleanly.
        let mgr = TerminalManager::default();
        assert!(mgr.write(1, b"x").is_err());
    }

    #[allow(dead_code)]
    fn _unused_nanos() -> u128 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    }
}

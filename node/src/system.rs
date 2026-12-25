//! Node-side system metrics, process listing and process kill.
//!
//! Sampling only runs while a panel connection holds an active subscription
//! (`SystemSession`). Process lists are capped at `MAX_PROCESSES` (top 200) and
//! report the matched total. Kill requires `confirm=true`, never signals the
//! node's own process tree, and reports permission/exited errors honestly.

use crate::protocol::{
    DiskUsage, NetworkThroughput, NodeMessage, ProcessInfo, SystemCpu, SystemMemory,
    SystemMetrics, SystemOs,
};
use crate::{hostname, now_ms, NODE_VERSION};
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};
use sysinfo::{
    CpuRefreshKind, Disks, MemoryRefreshKind, Networks, ProcessesToUpdate, RefreshKind, System,
    Users,
};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::Message;

pub const DEFAULT_INTERVAL_MS: u64 = 2000;
pub const MIN_INTERVAL_MS: u64 = 250;
pub const MAX_INTERVAL_MS: u64 = 60_000;
pub const MAX_PROCESSES: usize = 200;
pub const KILL_GRACE_MS: u64 = 500;
pub const KILL_FORCE_WAIT_MS: u64 = 1500;
const CPU_WARMUP: Duration = sysinfo::MINIMUM_CPU_UPDATE_INTERVAL;

/// Result of a process list request (wrapped into `NodeMessage::ProcessListResult`).
#[derive(Debug, Clone, PartialEq)]
pub struct ProcessListResult {
    pub processes: Vec<ProcessInfo>,
    pub total: u32,
    pub returned: u32,
    pub sampled_at_ms: u64,
    pub sort: String,
    pub order: String,
    pub search: Option<String>,
}

/// Result of a successful kill request (wrapped into `NodeMessage::ProcessKillResult`).
#[derive(Debug, Clone, PartialEq)]
pub struct ProcessKillResult {
    pub pid: u32,
    pub mode: String,
    pub exited: bool,
    pub verified: bool,
    pub message: Option<String>,
}

pub fn clamp_interval(ms: u64) -> u64 {
    ms.clamp(MIN_INTERVAL_MS, MAX_INTERVAL_MS)
}

fn pct(part: u64, total: u64) -> f32 {
    if total == 0 {
        0.0
    } else {
        ((part as f64 / total as f64) * 100.0) as f32
    }
}

/// Samples CPU/RAM/disks/network for one subscription. CPU% and network rates
/// are differences between refreshes, so `new()` takes the baseline and the
/// caller waits `CPU_WARMUP` before the first `sample()`.
pub struct SystemSampler {
    sys: Option<System>,
    disks: Option<Disks>,
    networks: Option<Networks>,
    prev_rx: u64,
    prev_tx: u64,
    prev_at: Instant,
}

impl SystemSampler {
    pub fn new() -> Self {
        let sys = System::new_with_specifics(
            RefreshKind::nothing()
                .with_cpu(CpuRefreshKind::everything())
                .with_memory(MemoryRefreshKind::everything()),
        )
        .ok();
        let disks = Disks::new_with_refreshed_list().ok();
        let networks = Networks::new_with_refreshed_list().ok();
        let (prev_rx, prev_tx) = networks
            .as_ref()
            .map(network_totals)
            .unwrap_or((0, 0));
        Self {
            sys,
            disks,
            networks,
            prev_rx,
            prev_tx,
            prev_at: Instant::now(),
        }
    }

    pub fn sample(&mut self) -> SystemMetrics {
        let mut cpu = SystemCpu {
            aggregate_pct: 0.0,
            cores: 0,
            per_core_pct: Vec::new(),
        };
        let mut memory = SystemMemory {
            total_bytes: 0,
            used_bytes: 0,
            available_bytes: 0,
            used_pct: 0.0,
            swap_total_bytes: 0,
            swap_used_bytes: 0,
            swap_used_pct: 0.0,
        };
        if let Some(sys) = &mut self.sys {
            sys.refresh_cpu_usage();
            sys.refresh_memory();
            let per_core_pct: Vec<f32> = sys
                .cpus()
                .iter()
                .map(|c| c.usage().clamp(0.0, 100.0))
                .collect();
            cpu = SystemCpu {
                aggregate_pct: sys.global_cpu_usage().clamp(0.0, 100.0),
                cores: per_core_pct.len() as u32,
                per_core_pct,
            };
            let total_bytes = sys.total_memory();
            let used_bytes = sys.used_memory();
            let available_bytes = sys.available_memory();
            let swap_total_bytes = sys.total_swap();
            let swap_used_bytes = sys.used_swap();
            memory = SystemMemory {
                total_bytes,
                used_bytes,
                available_bytes,
                used_pct: pct(used_bytes, total_bytes),
                swap_total_bytes,
                swap_used_bytes,
                swap_used_pct: pct(swap_used_bytes, swap_total_bytes),
            };
        }

        let mut disks_out: Vec<DiskUsage> = Vec::new();
        if let Some(disks) = &mut self.disks {
            disks.refresh(true);
            for disk in disks.iter() {
                let total = disk.total_space();
                let available = disk.available_space();
                let used = total.saturating_sub(available);
                disks_out.push(DiskUsage {
                    mount: disk.mount_point().to_string_lossy().to_string(),
                    name: disk.name().to_string_lossy().to_string(),
                    total_bytes: total,
                    used_bytes: used,
                    available_bytes: available,
                    used_pct: pct(used, total),
                    removable: disk.is_removable(),
                });
            }
        }
        disks_out.sort_by(|a, b| a.mount.cmp(&b.mount));
        disks_out.dedup_by(|a, b| a.mount == b.mount);

        let (rx_total, tx_total) = if let Some(networks) = &mut self.networks {
            networks.refresh(true);
            network_totals(networks)
        } else {
            (self.prev_rx, self.prev_tx)
        };
        let elapsed = self.prev_at.elapsed().as_secs_f64();
        let (rx_rate, tx_rate) = if elapsed > 0.0 {
            let rx = rx_total.saturating_sub(self.prev_rx) as f64 / elapsed;
            let tx = tx_total.saturating_sub(self.prev_tx) as f64 / elapsed;
            (rx as u64, tx as u64)
        } else {
            (0, 0)
        };
        self.prev_rx = rx_total;
        self.prev_tx = tx_total;
        self.prev_at = Instant::now();
        let network = NetworkThroughput {
            rx_bytes_per_sec: rx_rate,
            tx_bytes_per_sec: tx_rate,
            total_received_bytes: rx_total,
            total_transmitted_bytes: tx_total,
            sampled_secs: elapsed as f32,
        };

        SystemMetrics {
            ts_ms: now_ms(),
            cpu,
            memory,
            disks: disks_out,
            network,
            uptime_secs: System::uptime().unwrap_or(0),
            os: SystemOs {
                name: System::long_os_version()
                    .or_else(|_| System::name())
                    .unwrap_or_else(|_| std::env::consts::OS.to_string()),
                os_version: System::os_version().unwrap_or_default(),
                kernel_version: System::kernel_version().unwrap_or_default(),
                hostname: hostname(),
            },
            node_version: NODE_VERSION.to_string(),
        }
    }
}

fn network_totals(networks: &Networks) -> (u64, u64) {
    let mut rx = 0u64;
    let mut tx = 0u64;
    for data in networks.values() {
        rx = rx.saturating_add(data.total_received());
        tx = tx.saturating_add(data.total_transmitted());
    }
    (rx, tx)
}

fn send_json(tx: &mpsc::Sender<Message>, msg: &NodeMessage) -> bool {
    let Ok(text) = serde_json::to_string(msg) else {
        return false;
    };
    tx.try_send(Message::Text(text.into())).is_ok()
}

/// Per-connection system subscription state. The sampler task exists only while
/// subscribed; dropping or unsubscribing aborts it, so an idle node does no
/// system sampling beyond its heartbeat.
pub struct SystemSession {
    sampler: Option<JoinHandle<()>>,
}

impl Default for SystemSession {
    fn default() -> Self {
        Self::new()
    }
}

impl SystemSession {
    pub fn new() -> Self {
        Self { sampler: None }
    }

    pub fn is_subscribed(&self) -> bool {
        self.sampler.is_some()
    }

    /// Start (or restart) sampling at the clamped interval and ack the request.
    pub fn subscribe(
        &mut self,
        ws_tx: mpsc::Sender<Message>,
        request_id: Option<String>,
        requested_interval_ms: Option<u64>,
    ) -> u64 {
        self.stop();
        let interval_ms = clamp_interval(requested_interval_ms.unwrap_or(DEFAULT_INTERVAL_MS));
        let _ = send_json(
            &ws_tx,
            &NodeMessage::SystemSubscribed {
                request_id,
                interval_ms,
            },
        );
        let tx = ws_tx.clone();
        let handle = tokio::spawn(async move {
            let mut sampler = SystemSampler::new();
            tokio::time::sleep(CPU_WARMUP).await;
            let mut ticker = tokio::time::interval(Duration::from_millis(interval_ms));
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                ticker.tick().await;
                let metrics = sampler.sample();
                let Ok(text) =
                    serde_json::to_string(&NodeMessage::SystemMetrics { metrics })
                else {
                    break;
                };
                if tx.send(Message::Text(text.into())).await.is_err() {
                    break;
                }
            }
        });
        self.sampler = Some(handle);
        interval_ms
    }

    pub fn unsubscribe(&mut self, ws_tx: &mpsc::Sender<Message>, request_id: Option<String>) {
        self.stop();
        let _ = send_json(&ws_tx, &NodeMessage::SystemUnsubscribed { request_id });
    }

    pub fn stop(&mut self) {
        if let Some(handle) = self.sampler.take() {
            handle.abort();
        }
    }
}

impl Drop for SystemSession {
    fn drop(&mut self) {
        self.stop();
    }
}

struct ProcessSampler {
    sys: Option<System>,
    users: Option<Users>,
    last_refresh: Instant,
}

impl ProcessSampler {
    fn new() -> Self {
        let Ok(mut sys) = System::new() else {
            return Self {
                sys: None,
                users: None,
                last_refresh: Instant::now(),
            };
        };
        sys.refresh_processes(ProcessesToUpdate::All, true);
        let users = Users::new_with_refreshed_list().ok();
        Self {
            sys: Some(sys),
            users,
            last_refresh: Instant::now(),
        }
    }

    /// Refresh process CPU% over at least the minimum CPU update window.
    fn refresh(&mut self) {
        let elapsed = self.last_refresh.elapsed();
        if elapsed < CPU_WARMUP {
            std::thread::sleep(CPU_WARMUP - elapsed);
        }
        if let Some(sys) = &mut self.sys {
            sys.refresh_processes(ProcessesToUpdate::All, true);
        }
        self.last_refresh = Instant::now();
    }

    fn refresh_fast(&mut self) {
        if let Some(sys) = &mut self.sys {
            sys.refresh_processes(ProcessesToUpdate::All, true);
        }
    }

    fn parents(&self) -> HashMap<u32, u32> {
        let mut out = HashMap::new();
        let Some(sys) = &self.sys else {
            return out;
        };
        for (pid, p) in sys.processes() {
            if let Some(parent) = p.parent() {
                out.insert(pid.as_u32(), parent.as_u32());
            }
        }
        out
    }

    fn collect(&self) -> Vec<ProcessInfo> {
        let Some(sys) = &self.sys else {
            return Vec::new();
        };
        let mut out = Vec::with_capacity(sys.processes().len());
        for (pid, p) in sys.processes() {
            let user = p
                .user_id()
                .and_then(|uid| {
                    self.users
                        .as_ref()
                        .and_then(|users| users.get_user_by_id(uid))
                        .map(|u| u.name().to_string())
                })
                .filter(|name| !name.is_empty())
                .unwrap_or_else(|| "unknown".to_string());
            let cpu = p.cpu_usage();
            out.push(ProcessInfo {
                pid: pid.as_u32(),
                name: p.name().to_string_lossy().trim().to_string(),
                user,
                cpu_pct: if cpu.is_finite() { cpu.max(0.0) } else { 0.0 },
                memory_bytes: p.memory(),
                parent_pid: p.parent().map(|parent| parent.as_u32()),
            });
        }
        out
    }
}

pub struct SystemService {
    self_pid: u32,
    /// Created lazily on the first process list or kill, so an idle node does no
    /// process scanning at all.
    procs: Mutex<Option<ProcessSampler>>,
}

impl Default for SystemService {
    fn default() -> Self {
        Self::new()
    }
}

impl SystemService {
    pub fn new() -> Self {
        Self {
            self_pid: std::process::id(),
            procs: Mutex::new(None),
        }
    }

    pub fn self_pid(&self) -> u32 {
        self.self_pid
    }

    pub fn process_list(
        &self,
        sort: &str,
        order: &str,
        search: Option<&str>,
        limit: Option<u32>,
    ) -> ProcessListResult {
        let mut guard = match self.procs.lock() {
            Ok(p) => p,
            Err(poisoned) => poisoned.into_inner(),
        };
        let procs = guard.get_or_insert_with(ProcessSampler::new);
        procs.refresh();
        let mut rows = procs.collect();
        drop(guard);

        let sort_key = normalize_sort(sort);
        let order_key = normalize_order(order, sort_key);
        let search_clean = search
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        if let Some(needle) = &search_clean {
            let needle_lower = needle.to_lowercase();
            rows.retain(|p| {
                p.name.to_lowercase().contains(&needle_lower)
                    || p.user.to_lowercase().contains(&needle_lower)
                    || p.pid.to_string() == needle_lower
            });
        }

        let desc = order_key == "desc";
        match sort_key {
            "pid" => rows.sort_by(|a, b| a.pid.cmp(&b.pid)),
            "name" => rows.sort_by(|a, b| {
                a.name
                    .to_lowercase()
                    .cmp(&b.name.to_lowercase())
                    .then(a.pid.cmp(&b.pid))
            }),
            "user" => rows.sort_by(|a, b| {
                a.user
                    .to_lowercase()
                    .cmp(&b.user.to_lowercase())
                    .then(a.pid.cmp(&b.pid))
            }),
            "memory" => rows.sort_by(|a, b| {
                a.memory_bytes
                    .cmp(&b.memory_bytes)
                    .then(a.pid.cmp(&b.pid))
            }),
            _ => rows.sort_by(|a, b| {
                a.cpu_pct
                    .partial_cmp(&b.cpu_pct)
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then(a.pid.cmp(&b.pid))
            }),
        }
        if desc {
            rows.reverse();
        }

        let total = rows.len() as u32;
        let cap = limit
            .map(|l| l as usize)
            .unwrap_or(MAX_PROCESSES)
            .clamp(1, MAX_PROCESSES);
        if rows.len() > cap {
            rows.truncate(cap);
        }
        let returned = rows.len() as u32;
        ProcessListResult {
            processes: rows,
            total,
            returned,
            sampled_at_ms: now_ms(),
            sort: sort_key.to_string(),
            order: order_key.to_string(),
            search: search_clean,
        }
    }

    pub fn kill(
        &self,
        pid: u32,
        force: bool,
        confirm: bool,
    ) -> Result<ProcessKillResult, (String, String)> {
        let self_tree = {
            let mut guard = match self.procs.lock() {
                Ok(p) => p,
                Err(poisoned) => poisoned.into_inner(),
            };
            let procs = guard.get_or_insert_with(ProcessSampler::new);
            procs.refresh_fast();
            let parents = procs.parents();
            is_in_self_tree(pid, self.self_pid, &parents)
        };
        execute_kill(
            pid,
            force,
            confirm,
            self_tree,
            || process_alive(pid),
            || signal_process(pid, force),
            KILL_GRACE_MS,
            KILL_FORCE_WAIT_MS,
        )
    }
}

fn normalize_sort(sort: &str) -> &'static str {
    match sort.trim().to_lowercase().as_str() {
        "memory" | "mem" | "ram" => "memory",
        "pid" => "pid",
        "name" => "name",
        "user" => "user",
        _ => "cpu",
    }
}

fn normalize_order(order: &str, sort: &str) -> &'static str {
    match order.trim().to_lowercase().as_str() {
        "asc" => "asc",
        "desc" => "desc",
        _ => match sort {
            "cpu" | "memory" => "desc",
            _ => "asc",
        },
    }
}

/// True when `target` is the node process itself, an ancestor of the node, or a
/// descendant of the node. Such a target must never be killed from the UI.
pub fn is_in_self_tree(target: u32, self_pid: u32, parents: &HashMap<u32, u32>) -> bool {
    if target == self_pid {
        return true;
    }
    let mut cur = target;
    for _ in 0..128 {
        match parents.get(&cur) {
            Some(&parent) if parent != 0 && parent != cur => {
                if parent == self_pid {
                    return true;
                }
                cur = parent;
            }
            _ => break,
        }
    }
    let mut cur = self_pid;
    for _ in 0..128 {
        match parents.get(&cur) {
            Some(&parent) if parent != 0 && parent != cur => {
                if parent == target {
                    return true;
                }
                cur = parent;
            }
            _ => break,
        }
    }
    false
}

type KillError = (String, String);

#[allow(clippy::too_many_arguments)]
fn execute_kill<A, S>(
    pid: u32,
    force: bool,
    confirm: bool,
    self_tree: bool,
    alive: A,
    signal: S,
    grace_ms: u64,
    force_wait_ms: u64,
) -> Result<ProcessKillResult, KillError>
where
    A: Fn() -> bool,
    S: FnOnce() -> Result<(), KillError>,
{
    if !confirm {
        return Err((
            "confirmation_required".to_string(),
            format!("killing process {pid} requires confirm=true; show a confirmation first"),
        ));
    }
    if pid == 0 {
        return Err(("invalid_request".to_string(), "pid must be greater than 0".to_string()));
    }
    if self_tree {
        return Err((
            "self_tree_blocked".to_string(),
            format!(
                "process {pid} is the Pilcrow node or part of its own process tree; \
                 killing it would stop this machine's connection"
            ),
        ));
    }
    if !alive() {
        return Err((
            "process_exited".to_string(),
            format!("process {pid} is no longer running"),
        ));
    }
    signal()?;
    let mode = if force { "force" } else { "graceful" };
    let wait_ms = if force { force_wait_ms } else { grace_ms };
    let deadline = Instant::now() + Duration::from_millis(wait_ms);
    while alive() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    if !alive() {
        return Ok(ProcessKillResult {
            pid,
            mode: mode.to_string(),
            exited: true,
            verified: true,
            message: None,
        });
    }
    if force {
        return Err((
            "kill_not_verified".to_string(),
            format!("process {pid} is still running after force kill"),
        ));
    }
    Ok(ProcessKillResult {
        pid,
        mode: mode.to_string(),
        exited: false,
        verified: true,
        message: Some(format!(
            "process {pid} did not exit within {grace_ms}ms after a graceful signal; \
             use force kill to terminate it"
        )),
    })
}

#[cfg(unix)]
fn process_alive(pid: u32) -> bool {
    crate::registry::process_exists(pid)
}

#[cfg(windows)]
fn process_alive(pid: u32) -> bool {
    use sysinfo::Pid;
    let Ok(mut sys) = System::new() else {
        return false;
    };
    sys.refresh_processes(ProcessesToUpdate::Some(&[Pid::from_u32(pid)]), true);
    sys.process(Pid::from_u32(pid)).is_some()
}

#[cfg(not(any(unix, windows)))]
fn process_alive(_pid: u32) -> bool {
    false
}

#[cfg(unix)]
fn map_kill_errno(pid: u32, errno: Option<i32>) -> KillError {
    match errno {
        Some(libc::EPERM) => (
            "permission_denied".to_string(),
            format!(
                "permission denied: cannot signal process {pid} (it is owned by another user \
                 or the node lacks permission)"
            ),
        ),
        Some(libc::ESRCH) => (
            "process_exited".to_string(),
            format!("process {pid} is no longer running"),
        ),
        other => (
            "kill_failed".to_string(),
            format!("could not signal process {pid}: errno {other:?}"),
        ),
    }
}

#[cfg(unix)]
fn signal_process(pid: u32, force: bool) -> Result<(), KillError> {
    let signum = if force { libc::SIGKILL } else { libc::SIGTERM };
    let rc = unsafe { libc::kill(pid as i32, signum) };
    if rc == 0 {
        return Ok(());
    }
    let errno = std::io::Error::last_os_error().raw_os_error();
    Err(map_kill_errno(pid, errno))
}

#[cfg(windows)]
fn signal_process(pid: u32, force: bool) -> Result<(), KillError> {
    // Unproven on Windows: taskkill without /F asks GUI windows to close
    // (WM_CLOSE); /F terminates. Verification still happens via process_alive.
    let mut cmd = std::process::Command::new("taskkill");
    cmd.args(["/PID", &pid.to_string()]);
    if force {
        cmd.arg("/F");
    }
    let out = cmd
        .output()
        .map_err(|e| ("kill_failed".to_string(), format!("taskkill could not run: {e}")))?;
    if out.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&out.stderr).trim().to_lowercase();
    if stderr.contains("access is denied") {
        Err((
            "permission_denied".to_string(),
            format!("permission denied: cannot kill process {pid}"),
        ))
    } else if stderr.contains("not found")
        || stderr.contains("no running instance")
        || stderr.contains("could not be found")
    {
        Err((
            "process_exited".to_string(),
            format!("process {pid} is no longer running"),
        ))
    } else {
        Err((
            "kill_failed".to_string(),
            format!("taskkill failed for process {pid}: {stderr}"),
        ))
    }
}

#[cfg(not(any(unix, windows)))]
fn signal_process(pid: u32, _force: bool) -> Result<(), KillError> {
    Err((
        "kill_not_supported".to_string(),
        format!("killing process {pid} is not supported on this platform"),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    #[test]
    fn interval_is_clamped_around_the_default() {
        assert_eq!(clamp_interval(0), MIN_INTERVAL_MS);
        assert_eq!(clamp_interval(100), MIN_INTERVAL_MS);
        assert_eq!(clamp_interval(2000), 2000);
        assert_eq!(clamp_interval(999_999), MAX_INTERVAL_MS);
    }

    #[test]
    fn kill_rules_require_confirm_block_self_tree_and_report_errors() {
        // Confirmation is mandatory.
        let err = execute_kill(5, false, false, false, || true, || Ok(()), 5, 5).unwrap_err();
        assert_eq!(err.0, "confirmation_required");
        assert!(err.1.contains("confirm=true"));

        // Self tree is blocked with an explanation, before any signal is sent.
        let signalled = Arc::new(AtomicBool::new(false));
        let s2 = signalled.clone();
        let err = execute_kill(
            5,
            true,
            true,
            true,
            || true,
            move || {
                s2.store(true, Ordering::SeqCst);
                Ok(())
            },
            5,
            5,
        )
        .unwrap_err();
        assert_eq!(err.0, "self_tree_blocked");
        assert!(err.1.contains("own process tree"));
        assert!(!signalled.load(Ordering::SeqCst), "no signal on blocked kill");

        // Already-exited process is reported honestly, not as a kill.
        let err = execute_kill(5, false, true, false, || false, || Ok(()), 5, 5).unwrap_err();
        assert_eq!(err.0, "process_exited");

        // Permission denied from the signal syscall is propagated.
        let err = execute_kill(
            5,
            false,
            true,
            false,
            || true,
            || Err(("permission_denied".to_string(), "permission denied".to_string())),
            5,
            5,
        )
        .unwrap_err();
        assert_eq!(err.0, "permission_denied");

        // Graceful kill that does not exit returns exited=false and asks for force.
        let alive = Arc::new(AtomicBool::new(true));
        let result = execute_kill(
            5,
            false,
            true,
            false,
            {
                let a = alive.clone();
                move || a.load(Ordering::SeqCst)
            },
            || Ok(()),
            10,
            10,
        )
        .unwrap();
        assert_eq!(result.mode, "graceful");
        assert!(!result.exited);
        assert!(result.verified);
        assert!(result.message.unwrap().contains("force kill"));

        // Force kill that still refuses to die is an honest unverified error.
        let alive = Arc::new(AtomicBool::new(true));
        let err = execute_kill(
            5,
            true,
            true,
            false,
            {
                let a = alive.clone();
                move || a.load(Ordering::SeqCst)
            },
            || Ok(()),
            10,
            10,
        )
        .unwrap_err();
        assert_eq!(err.0, "kill_not_verified");

        // Process exiting during the wait is verified success.
        let alive = Arc::new(AtomicBool::new(true));
        let a2 = alive.clone();
        let result = execute_kill(
            5,
            false,
            true,
            false,
            move || a2.load(Ordering::SeqCst),
            move || {
                alive.store(false, Ordering::SeqCst);
                Ok(())
            },
            50,
            50,
        )
        .unwrap();
        assert!(result.exited);
        assert!(result.verified);
        assert_eq!(result.mode, "graceful");
    }

    #[test]
    fn self_tree_detection_covers_self_ancestors_and_descendants() {
        let mut parents = HashMap::new();
        parents.insert(10, 1); // node
        parents.insert(11, 10); // terminal shell child of node
        parents.insert(12, 11); // grandchild
        parents.insert(20, 1); // unrelated
        assert!(is_in_self_tree(10, 10, &parents));
        assert!(is_in_self_tree(11, 10, &parents));
        assert!(is_in_self_tree(12, 10, &parents));
        assert!(!is_in_self_tree(20, 10, &parents));
        // Ancestor of the node (pid 1 is the node's parent here) is blocked.
        assert!(is_in_self_tree(1, 10, &parents));
    }

    #[cfg(target_os = "linux")]
    fn read_first_u64(path: &str, key: &str) -> u64 {
        let raw = std::fs::read_to_string(path).unwrap_or_default();
        for line in raw.lines() {
            if let Some(rest) = line.strip_prefix(key) {
                if let Some(tok) = rest.split_whitespace().next() {
                    if let Ok(v) = tok.parse::<u64>() {
                        return v;
                    }
                }
            }
        }
        0
    }

    #[cfg(target_os = "linux")]
    fn proc_net_totals() -> (u64, u64) {
        let raw = std::fs::read_to_string("/proc/net/dev").unwrap_or_default();
        let mut rx = 0u64;
        let mut tx = 0u64;
        for line in raw.lines().skip(2) {
            let Some((_name, rest)) = line.split_once(':') else {
                continue;
            };
            let cols: Vec<&str> = rest.split_whitespace().collect();
            if cols.len() >= 9 {
                rx += cols[0].parse::<u64>().unwrap_or(0);
                tx += cols[8].parse::<u64>().unwrap_or(0);
            }
        }
        (rx, tx)
    }

    #[cfg(target_os = "linux")]
    fn proc_stat_times() -> (u64, u64) {
        let raw = std::fs::read_to_string("/proc/stat").unwrap_or_default();
        let line = raw.lines().next().unwrap_or("");
        let vals: Vec<u64> = line
            .split_whitespace()
            .skip(1)
            .filter_map(|t| t.parse::<u64>().ok())
            .collect();
        let idle = vals.get(3).copied().unwrap_or(0) + vals.get(4).copied().unwrap_or(0);
        let total: u64 = vals.iter().take(8).sum();
        (idle, total)
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_metrics_match_os_tools_within_5_percent() {
        let mut sampler = SystemSampler::new();
        std::thread::sleep(CPU_WARMUP);
        // Align the sampler's CPU baseline with the /proc/stat window start and
        // use a 1s window so the two measurements differ only by read skew.
        let _ = sampler.sample();
        let (t0_idle, t0_total) = proc_stat_times();
        let meminfo_before = std::fs::read_to_string("/proc/meminfo").unwrap_or_default();
        let (net_rx_before, net_tx_before) = proc_net_totals();
        std::thread::sleep(Duration::from_millis(1000));
        let metrics = sampler.sample();
        let (t1_idle, t1_total) = proc_stat_times();
        let (net_rx_after, net_tx_after) = proc_net_totals();

        // CPU: compare sampler aggregate with the /proc/stat delta over the same window.
        let total_delta = t1_total.saturating_sub(t0_total);
        let idle_delta = t1_idle.saturating_sub(t0_idle);
        let proc_cpu = if total_delta > 0 {
            100.0 * (1.0 - idle_delta as f64 / total_delta as f64)
        } else {
            0.0
        };
        let cpu_msg = format!(
            "cpu: sampler={:.2}% /proc/stat={:.2}%",
            metrics.cpu.aggregate_pct, proc_cpu
        );
        println!("{cpu_msg}");
        assert!(
            (metrics.cpu.aggregate_pct as f64 - proc_cpu).abs() <= 5.0,
            "{cpu_msg}"
        );
        assert!(metrics.cpu.cores > 0);
        assert_eq!(metrics.cpu.per_core_pct.len() as u32, metrics.cpu.cores);
        assert!(metrics.cpu.per_core_pct.iter().all(|c| *c >= 0.0 && *c <= 100.0));

        // RAM: compare total and used (total - available) with /proc/meminfo.
        let mem_total_kb = read_first_u64("/proc/meminfo", "MemTotal:") ;
        let mem_avail_kb = read_first_u64("/proc/meminfo", "MemAvailable:");
        let _ = meminfo_before;
        let proc_total = mem_total_kb * 1024;
        let proc_used = (mem_total_kb.saturating_sub(mem_avail_kb)) * 1024;
        let total_rel = (metrics.memory.total_bytes as f64 - proc_total as f64).abs()
            / proc_total.max(1) as f64
            * 100.0;
        let used_abs = (metrics.memory.used_bytes as f64 - proc_used as f64).abs();
        let used_tol = (proc_used as f64 * 0.05).max(8.0 * 1024.0 * 1024.0);
        println!(
            "memory: sampler total={} used={} /proc/meminfo total={} used={} (total diff {:.3}%, used diff {:.1}MB)",
            metrics.memory.total_bytes,
            metrics.memory.used_bytes,
            proc_total,
            proc_used,
            total_rel,
            used_abs / (1024.0 * 1024.0)
        );
        assert!(total_rel <= 5.0, "memory total diff {total_rel}%");
        assert!(used_abs <= used_tol, "memory used diff {used_abs} bytes");
        assert!(metrics.memory.used_pct >= 0.0 && metrics.memory.used_pct <= 100.0);

        // Uptime vs /proc/uptime.
        let raw_uptime = std::fs::read_to_string("/proc/uptime").unwrap_or_default();
        let proc_uptime: f64 = raw_uptime
            .split_whitespace()
            .next()
            .and_then(|s| s.parse().ok())
            .unwrap_or(0.0);
        println!(
            "uptime: sampler={}s /proc/uptime={:.0}s",
            metrics.uptime_secs, proc_uptime
        );
        assert!(
            (metrics.uptime_secs as f64 - proc_uptime).abs() <= 5.0,
            "uptime diff too large"
        );

        // Network lifetime counters vs /proc/net/dev (all interfaces).
        let rx_tol = ((net_rx_after as f64) * 0.05).max(256.0 * 1024.0);
        let tx_tol = ((net_tx_after as f64) * 0.05).max(256.0 * 1024.0);
        let rx_diff = (metrics.network.total_received_bytes as f64 - net_rx_after as f64).abs();
        let tx_diff = (metrics.network.total_transmitted_bytes as f64 - net_tx_after as f64).abs();
        println!(
            "network: sampler rx={} tx={} /proc/net/dev rx={} tx={} delta_before_rx={} delta_before_tx={}",
            metrics.network.total_received_bytes,
            metrics.network.total_transmitted_bytes,
            net_rx_after,
            net_tx_after,
            net_rx_before,
            net_tx_before
        );
        assert!(rx_diff <= rx_tol, "network rx diff {rx_diff} > {rx_tol}");
        assert!(tx_diff <= tx_tol, "network tx diff {tx_diff} > {tx_tol}");

        // Disks: at least one mount, and each readable mount matches statvfs within 5%.
        assert!(!metrics.disks.is_empty(), "expected at least one mounted disk");
        let mut compared = 0;
        for disk in &metrics.disks {
            assert!(disk.used_bytes <= disk.total_bytes);
            assert!(disk.used_pct >= 0.0 && disk.used_pct <= 100.0);
            if let Ok(cpath) = std::ffi::CString::new(disk.mount.clone()) {
                let mut buf: libc::statvfs = unsafe { std::mem::zeroed() };
                if unsafe { libc::statvfs(cpath.as_ptr(), &mut buf) } == 0 {
                    let total = (buf.f_blocks as u64).saturating_mul(buf.f_frsize as u64);
                    let avail = (buf.f_bavail as u64).saturating_mul(buf.f_frsize as u64);
                    if total > 0 {
                        let total_rel = (disk.total_bytes as f64 - total as f64).abs()
                            / total as f64
                            * 100.0;
                        let avail_tol = (avail as f64 * 0.05).max(8.0 * 1024.0 * 1024.0);
                        let avail_diff =
                            (disk.available_bytes as f64 - avail as f64).abs();
                        println!(
                            "disk {}: sampler total={} avail={} statvfs total={} avail={}",
                            disk.mount, disk.total_bytes, disk.available_bytes, total, avail
                        );
                        assert!(total_rel <= 5.0, "disk {} total diff {total_rel}%", disk.mount);
                        assert!(
                            avail_diff <= avail_tol,
                            "disk {} available diff {avail_diff}",
                            disk.mount
                        );
                        compared += 1;
                    }
                }
            }
        }
        assert!(compared > 0, "no disk mount could be compared with statvfs");

        // OS / kernel / hostname / node version.
        let kernel = std::fs::read_to_string("/proc/sys/kernel/osrelease")
            .unwrap_or_default()
            .trim()
            .to_string();
        assert_eq!(metrics.os.kernel_version, kernel);
        assert_eq!(metrics.os.hostname, hostname());
        assert_eq!(metrics.node_version, NODE_VERSION);
        assert!(!metrics.os.name.is_empty());
    }

    #[test]
    fn cpu_usage_rises_with_load() {
        let mut sampler = SystemSampler::new();
        std::thread::sleep(CPU_WARMUP);
        let stop = Arc::new(AtomicBool::new(false));
        let mut threads = Vec::new();
        for _ in 0..2 {
            let stop = stop.clone();
            threads.push(std::thread::spawn(move || {
                let mut x: u64 = 1;
                while !stop.load(Ordering::Relaxed) {
                    x = x.wrapping_mul(6364136223846793005).wrapping_add(1);
                    std::hint::black_box(x);
                }
            }));
        }
        std::thread::sleep(Duration::from_millis(600));
        let metrics = sampler.sample();
        stop.store(true, Ordering::Relaxed);
        for t in threads {
            let _ = t.join();
        }
        assert!(metrics.cpu.aggregate_pct > 0.0, "expected CPU load above 0%");
        assert!(metrics.cpu.aggregate_pct <= 100.0);
    }

    #[test]
    fn process_list_sorts_searches_and_caps_results() {
        let service = SystemService::new();
        // Spawn a known child process (its name is "sleep" on Unix).
        #[cfg(unix)]
        let child = {
            use std::process::{Command, Stdio};
            Command::new("sh")
                .args(["-c", "sleep 30"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap()
        };
        #[cfg(not(unix))]
        let child: Option<std::process::Child> = None;

        let all = service.process_list("pid", "asc", None, None);
        assert!(all.total >= 1);
        assert_eq!(all.returned, all.processes.len() as u32);
        assert!(all.returned <= MAX_PROCESSES as u32);
        assert!(all.processes.windows(2).all(|w| w[0].pid <= w[1].pid));

        let desc = service.process_list("pid", "desc", None, None);
        assert!(desc.processes.windows(2).all(|w| w[0].pid >= w[1].pid));

        for sort in ["cpu", "memory", "name", "user"] {
            let res = service.process_list(sort, "desc", None, None);
            assert_eq!(res.sort, sort);
            assert_eq!(res.order, "desc");
            assert!(res.returned <= MAX_PROCESSES as u32);
            assert_eq!(res.returned, res.processes.len() as u32);
        }
        let by_mem = service.process_list("ram", "desc", None, None);
        assert_eq!(by_mem.sort, "memory");
        assert!(by_mem
            .processes
            .windows(2)
            .all(|w| w[0].memory_bytes >= w[1].memory_bytes));
        let by_cpu = service.process_list("", "", None, None);
        assert_eq!((by_cpu.sort.as_str(), by_cpu.order.as_str()), ("cpu", "desc"));
        assert!(by_cpu
            .processes
            .windows(2)
            .all(|w| w[0].cpu_pct >= w[1].cpu_pct));

        // Search by the test process's own name finds the current test pid.
        let me = std::process::id();
        let my_name = all
            .processes
            .iter()
            .find(|p| p.pid == me)
            .map(|p| p.name.clone())
            .unwrap_or_default();
        assert!(!my_name.is_empty(), "own process must be in the list");
        let found = service.process_list("pid", "asc", Some(&my_name), Some(500));
        assert_eq!(found.returned, 1, "own-name search returns one row");
        assert_eq!(found.processes[0].pid, me);
        assert_eq!(found.sort, "pid");
        assert_eq!(found.order, "asc");
        assert!(found.search.as_deref() == Some(my_name.as_str()));
        assert!(!found.processes[0].user.is_empty());

        // Missing search text returns zero rows but keeps total honest.
        let none = service.process_list("cpu", "desc", Some("definitely-no-such-process-xyz"), None);
        assert_eq!(none.total, 0);
        assert_eq!(none.returned, 0);
        assert!(none.processes.is_empty());

        // limit is clamped to [1, MAX_PROCESSES].
        let one = service.process_list("pid", "asc", None, Some(1));
        assert_eq!(one.returned, 1);
        assert!(one.total >= 1);
        assert_eq!(one.processes.len(), 1);
        let huge = service.process_list("pid", "asc", None, Some(100_000));
        assert!(huge.returned <= MAX_PROCESSES as u32);

        #[cfg(unix)]
        {
            let pid = child.id();
            let child_found = service.process_list("pid", "asc", Some(&pid.to_string()), Some(10));
            assert!(
                child_found.processes.iter().any(|p| p.pid == pid),
                "spawned child pid {pid} must be searchable"
            );
            let mut child = child;
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    #[cfg(unix)]
    struct KillOnDrop(u32);
    #[cfg(unix)]
    impl Drop for KillOnDrop {
        fn drop(&mut self) {
            unsafe {
                libc::kill(self.0 as i32, libc::SIGKILL);
            }
        }
    }

    /// Spawn a process outside the node's own process tree by detaching it: the
    /// shell prints the child pid and exits, so the child is reparented away from
    /// the test/node process.
    #[cfg(unix)]
    fn spawn_detached(script: &str) -> u32 {
        use std::io::Read;
        use std::process::{Command, Stdio};
        let mut child = Command::new("sh")
            .args(["-c", &format!("({script}) >/dev/null 2>&1 & echo $!")])
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut out = String::new();
        child.stdout.take().unwrap().read_to_string(&mut out).unwrap();
        let _ = child.wait();
        let pid = out.trim().parse::<u32>().expect("detached pid");
        std::thread::sleep(Duration::from_millis(80));
        pid
    }

    #[cfg(unix)]
    #[test]
    fn kill_graceful_force_and_self_tree_blocked_with_real_processes() {
        let service = SystemService::new();
        let me = std::process::id();

        // The node's own pid is blocked.
        let err = service.kill(me, false, true).unwrap_err();
        assert_eq!(err.0, "self_tree_blocked");
        assert!(err.1.contains("own process tree"));
        // A child of the node (descendant) is blocked too.
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let child_pid = child.id();
        let err = service.kill(child_pid, false, true).unwrap_err();
        assert_eq!(err.0, "self_tree_blocked");
        let _ = child.kill();
        let _ = child.wait();

        // Confirmation is required even for a valid external target.
        let err = service.kill(me, false, false).unwrap_err();
        assert_eq!(err.0, "confirmation_required");

        // A pid that does not exist is reported as exited, not killed.
        let dead_pid = (4_000_000u32..4_194_000u32)
            .find(|p| !crate::registry::process_exists(*p))
            .expect("a free pid");
        let err = service.kill(dead_pid, false, true).unwrap_err();
        assert_eq!(err.0, "process_exited");

        // Graceful kill of a real external process: SIGTERM and verified exit.
        let graceful_pid = spawn_detached("sleep 30");
        let _guard = KillOnDrop(graceful_pid);
        assert!(crate::registry::process_exists(graceful_pid));
        assert!(!is_in_self_tree(
            graceful_pid,
            me,
            &{
                let mut guard = match service.procs.lock() {
                    Ok(p) => p,
                    Err(e) => e.into_inner(),
                };
                let procs = guard.get_or_insert_with(ProcessSampler::new);
                procs.refresh_fast();
                procs.parents()
            }
        ));
        let result = service.kill(graceful_pid, false, true).unwrap();
        assert_eq!(result.mode, "graceful");
        assert!(result.exited, "graceful kill must exit a normal process");
        assert!(result.verified);
        assert!(!crate::registry::process_exists(graceful_pid));
        std::mem::forget(_guard);

        // Stubborn process ignores SIGTERM: graceful reports still running, force kills it.
        let stubborn_pid = spawn_detached("trap '' TERM; while :; do sleep 1; done");
        let _guard2 = KillOnDrop(stubborn_pid);
        assert!(crate::registry::process_exists(stubborn_pid));
        let graceful = service.kill(stubborn_pid, false, true).unwrap();
        assert_eq!(graceful.mode, "graceful");
        assert!(!graceful.exited, "SIGTERM-ignoring process should still run");
        assert!(graceful.verified);
        assert!(graceful.message.unwrap().contains("force kill"));
        assert!(crate::registry::process_exists(stubborn_pid));
        let forced = service.kill(stubborn_pid, true, true).unwrap();
        assert_eq!(forced.mode, "force");
        assert!(forced.exited);
        assert!(forced.verified);
        assert!(!crate::registry::process_exists(stubborn_pid));
        std::mem::forget(_guard2);

        // Live permission-denied check when the test user is not root: pid 1 is
        // root-owned. We only call the signal helper directly, never init.
        if unsafe { libc::geteuid() } != 0 && crate::registry::process_exists(1) {
            let err = signal_process(1, false).unwrap_err();
            assert_eq!(err.0, "permission_denied", "{}", err.1);
        }
    }

    #[cfg(unix)]
    #[test]
    fn kill_errno_mapping_is_honest() {
        assert_eq!(map_kill_errno(7, Some(libc::EPERM)).0, "permission_denied");
        assert_eq!(map_kill_errno(7, Some(libc::ESRCH)).0, "process_exited");
        assert_eq!(map_kill_errno(7, Some(libc::EINVAL)).0, "kill_failed");
    }

    #[tokio::test]
    async fn subscription_samples_only_while_active() {
        let (tx, mut rx) = mpsc::channel::<Message>(32);
        let mut session = SystemSession::new();
        assert!(!session.is_subscribed());
        assert!(rx.try_recv().is_err(), "no sampling before subscribe");

        let interval = session.subscribe(tx.clone(), Some("sub-1".into()), Some(250));
        assert_eq!(interval, 250);
        assert!(session.is_subscribed());

        // First frame is the ack.
        let ack = rx.recv().await.unwrap();
        let Message::Text(text) = ack else {
            panic!("expected text ack");
        };
        let msg: NodeMessage = serde_json::from_str(text.as_str()).unwrap();
        match msg {
            NodeMessage::SystemSubscribed {
                request_id,
                interval_ms,
            } => {
                assert_eq!(request_id.as_deref(), Some("sub-1"));
                assert_eq!(interval_ms, 250);
            }
            other => panic!("unexpected ack {other:?}"),
        }

        // Then metrics arrive (after the 200ms CPU warm-up).
        let metrics_msg =
            tokio::time::timeout(Duration::from_secs(3), rx.recv())
                .await
                .expect("metrics frame timed out")
                .unwrap();
        let Message::Text(text) = metrics_msg else {
            panic!("expected text metrics");
        };
        let msg: NodeMessage = serde_json::from_str(text.as_str()).unwrap();
        match msg {
            NodeMessage::SystemMetrics { metrics } => {
                assert!(metrics.cpu.cores > 0);
                assert!(metrics.memory.total_bytes > 0);
                assert!(metrics.ts_ms > 0);
            }
            other => panic!("unexpected frame {other:?}"),
        }

        // At the configured 250ms interval we should get at least two more samples quickly.
        let mut more = 0;
        let deadline = tokio::time::Instant::now() + Duration::from_millis(900);
        while tokio::time::Instant::now() < deadline {
            match tokio::time::timeout_at(deadline, rx.recv()).await {
                Ok(Some(Message::Text(t))) => {
                    if let Ok(NodeMessage::SystemMetrics { .. }) =
                        serde_json::from_str::<NodeMessage>(t.as_str())
                    {
                        more += 1;
                        if more >= 2 {
                            break;
                        }
                    }
                }
                _ => break,
            }
        }
        assert!(more >= 2, "expected repeated samples while subscribed, got {more}");

        // Unsubscribe stops sampling and sends an ack.
        session.unsubscribe(&tx, Some("unsub-1".into()));
        assert!(!session.is_subscribed());
        // Drain any in-flight metrics, then expect the unsubscribe ack.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        let mut saw_unsub = false;
        while tokio::time::Instant::now() < deadline {
            match tokio::time::timeout_at(deadline, rx.recv()).await {
                Ok(Some(Message::Text(t))) => {
                    if let Ok(NodeMessage::SystemUnsubscribed { request_id }) =
                        serde_json::from_str::<NodeMessage>(t.as_str())
                    {
                        assert_eq!(request_id.as_deref(), Some("unsub-1"));
                        saw_unsub = true;
                        break;
                    }
                }
                _ => break,
            }
        }
        assert!(saw_unsub, "unsubscribe ack missing");

        // After unsubscribe, no further samples are produced even if we wait.
        tokio::time::sleep(Duration::from_millis(700)).await;
        let mut after = 0;
        while let Ok(msg) = rx.try_recv() {
            if let Message::Text(t) = msg {
                if let Ok(NodeMessage::SystemMetrics { .. }) =
                    serde_json::from_str::<NodeMessage>(t.as_str())
                {
                    after += 1;
                }
            }
        }
        assert_eq!(after, 0, "no sampling allowed after unsubscribe");
    }

    #[tokio::test]
    async fn subscription_interval_is_clamped_and_restart_replaces_old_task() {
        let (tx, mut rx) = mpsc::channel::<Message>(64);
        let mut session = SystemSession::new();
        let clamped = session.subscribe(tx.clone(), None, Some(1));
        assert_eq!(clamped, MIN_INTERVAL_MS);
        let _ = tokio::time::timeout(Duration::from_secs(2), rx.recv()).await.unwrap();
        // Restarting subscription aborts the old sampler and acks the new rate.
        let new_interval = session.subscribe(tx.clone(), Some("again".into()), Some(999_999));
        assert_eq!(new_interval, MAX_INTERVAL_MS);
        let ack = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .unwrap()
            .unwrap();
        let Message::Text(text) = ack else {
            panic!("expected ack");
        };
        match serde_json::from_str::<NodeMessage>(text.as_str()).unwrap() {
            NodeMessage::SystemSubscribed {
                request_id,
                interval_ms,
            } => {
                assert_eq!(request_id.as_deref(), Some("again"));
                assert_eq!(interval_ms, MAX_INTERVAL_MS);
            }
            other => panic!("unexpected {other:?}"),
        }
        session.stop();
        assert!(!session.is_subscribed());
    }

    /// Long measurement for the spec's "<1% CPU over 5 min" criterion. Ignored by
    /// default; run with `cargo test --release overhead_idle_5min -- --ignored`.
    #[cfg(target_os = "linux")]
    #[test]
    #[ignore]
    fn overhead_idle_5min() {
        let sample_every = Duration::from_secs(2);
        let total = Duration::from_secs(300);
        let mut sampler = SystemSampler::new();
        std::thread::sleep(CPU_WARMUP);
        let _ = sampler.sample();
        let cpu_now = || -> f64 {
            let mut ts = libc::timespec {
                tv_sec: 0,
                tv_nsec: 0,
            };
            unsafe {
                libc::clock_gettime(libc::CLOCK_PROCESS_CPUTIME_ID, &mut ts);
            }
            ts.tv_sec as f64 + ts.tv_nsec as f64 / 1e9
        };
        let cpu_start = cpu_now();
        let wall_start = Instant::now();
        let mut samples = 0u64;
        while wall_start.elapsed() < total {
            let metrics = sampler.sample();
            // Include the JSON conversion that the node performs for each push.
            let _ = serde_json::to_string(&NodeMessage::SystemMetrics { metrics });
            samples += 1;
            std::thread::sleep(sample_every);
        }
        let wall = wall_start.elapsed().as_secs_f64();
        let cpu = cpu_now() - cpu_start;
        let pct = cpu / wall * 100.0;
        println!(
            "idle sampling overhead: {samples} samples over {wall:.1}s, cpu={cpu:.4}s, overhead={pct:.4}%"
        );
        assert!(samples >= 100);
        assert!(pct < 1.0, "sampling overhead {pct:.3}% is not below 1%");
    }
}

use crate::now_ms;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TrackedProcess {
    pub pid: u32,
    pub start_time: Option<u64>,
    pub command: String,
    /// Who owns this process (for example `terminal:3:work`). Used for cleanup reporting.
    #[serde(default)]
    pub owner: Option<String>,
    /// Process group id captured at registration time (None if unknown).
    #[serde(default)]
    pub process_group: Option<i32>,
    pub registered_at_ms: u64,
}

#[derive(Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProcessRegistry {
    pub processes: Vec<TrackedProcess>,
}

pub fn registry_path(state_dir: &Path) -> PathBuf {
    state_dir.join("stray-processes.json")
}

impl ProcessRegistry {
    pub fn load(state_dir: &Path) -> Result<Self> {
        let path = registry_path(state_dir);
        if !path.exists() {
            return Ok(Self::default());
        }
        let raw = fs::read_to_string(&path)
            .with_context(|| format!("reading process registry {}", path.display()))?;
        if raw.trim().is_empty() {
            return Ok(Self::default());
        }
        serde_json::from_str(&raw).with_context(|| format!("parsing {}", path.display()))
    }

    pub fn save(&self, state_dir: &Path) -> Result<()> {
        fs::create_dir_all(state_dir)
            .with_context(|| format!("creating state dir {}", state_dir.display()))?;
        let path = registry_path(state_dir);
        let tmp = path.with_extension("json.tmp");
        let data = serde_json::to_vec_pretty(self)?;
        fs::write(&tmp, data).with_context(|| format!("writing {}", tmp.display()))?;
        fs::rename(&tmp, &path).with_context(|| format!("renaming to {}", path.display()))?;
        Ok(())
    }

    pub fn register(&mut self, pid: u32, command: impl Into<String>, registered_at_ms: u64) {
        self.register_owned(pid, command, None, registered_at_ms);
    }

    pub fn register_owned(
        &mut self,
        pid: u32,
        command: impl Into<String>,
        owner: Option<String>,
        registered_at_ms: u64,
    ) {
        self.processes.retain(|p| p.pid != pid);
        self.processes.push(TrackedProcess {
            pid,
            start_time: process_start_time(pid),
            command: command.into(),
            owner,
            process_group: current_process_group(pid),
            registered_at_ms,
        });
    }

    pub fn remove(&mut self, pid: u32) -> bool {
        let before = self.processes.len();
        self.processes.retain(|p| p.pid != pid);
        before != self.processes.len()
    }

    /// Kill still-live processes this node registered, then clear the registry.
    /// Uses the recorded process start time to avoid killing a recycled PID.
    /// Only processes whose termination is verified gone are reported as killed.
    pub fn cleanup(&mut self) -> Vec<u32> {
        self.cleanup_with(process_matches, terminate_process)
    }

    pub fn cleanup_with<F, K>(&mut self, mut is_same_process: F, mut kill: K) -> Vec<u32>
    where
        F: FnMut(u32, Option<u64>) -> bool,
        K: FnMut(u32, Option<i32>) -> bool,
    {
        let mut killed = Vec::new();
        for tracked in self.processes.drain(..) {
            if is_same_process(tracked.pid, tracked.start_time)
                && kill(tracked.pid, tracked.process_group)
            {
                killed.push(tracked.pid);
            }
        }
        killed
    }
}

pub fn register_child(state_dir: &Path, pid: u32, command: &str) -> Result<()> {
    let mut registry = ProcessRegistry::load(state_dir)?;
    registry.register(pid, command, now_ms());
    registry.save(state_dir)
}

pub fn register_child_owned(
    state_dir: &Path,
    pid: u32,
    command: &str,
    owner: &str,
) -> Result<()> {
    let mut registry = ProcessRegistry::load(state_dir)?;
    registry.register_owned(pid, command, Some(owner.to_string()), now_ms());
    registry.save(state_dir)
}

pub fn deregister_child(state_dir: &Path, pid: u32) -> Result<()> {
    let mut registry = ProcessRegistry::load(state_dir)?;
    if registry.remove(pid) {
        registry.save(state_dir)?;
    }
    Ok(())
}

pub fn cleanup_strays(state_dir: &Path) -> Result<Vec<u32>> {
    let mut registry = ProcessRegistry::load(state_dir)?;
    let killed = registry.cleanup();
    registry.save(state_dir)?;
    Ok(killed)
}

/// True if the process exists (zombies count as gone).
pub fn process_exists(pid: u32) -> bool {
    process_exists_impl(pid)
}

/// True if the process or anything in the given process group is still alive.
/// Pass `process_group = Some(pid)` when the process is known to be a group leader
/// (portable-pty uses setsid), because the group must still be checked after the
/// leader has exited.
pub fn process_tree_alive(pid: u32, process_group: Option<i32>) -> bool {
    #[cfg(target_os = "linux")]
    {
        let include_session = process_group == Some(pid as i32);
        !tree_live_pids_linux(pid as i32, include_session).is_empty()
    }
    #[cfg(all(unix, not(target_os = "linux")))]
    {
        if process_group == Some(pid as i32) {
            return process_exists(pid) || unsafe { libc::kill(-(pid as i32), 0) == 0 };
        }
        process_exists(pid)
    }
    #[cfg(not(unix))]
    {
        let _ = process_group;
        process_exists(pid)
    }
}

/// Kill a tracked process tree and verify it is gone. Returns true only when verified.
pub fn terminate_tree(pid: u32, process_group: Option<i32>) -> bool {
    terminate_process(pid, process_group)
}

#[cfg(unix)]
fn current_process_group(pid: u32) -> Option<i32> {
    let pgid = unsafe { libc::getpgid(pid as i32) };
    if pgid > 0 {
        Some(pgid)
    } else {
        None
    }
}

#[cfg(not(unix))]
fn current_process_group(_pid: u32) -> Option<i32> {
    None
}

fn process_matches(pid: u32, recorded_start: Option<u64>) -> bool {
    match recorded_start {
        Some(recorded) => process_start_time(pid) == Some(recorded) && process_exists(pid),
        None => process_exists(pid),
    }
}

#[cfg(target_os = "linux")]
struct LinuxStat {
    state: char,
    start_time: u64,
    pgrp: i32,
    session: i32,
    ppid: i32,
}

#[cfg(target_os = "linux")]
fn read_linux_stat(pid: u32) -> Option<LinuxStat> {
    let raw = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let close = raw.rfind(')')?;
    let rest = raw.get(close + 2..)?;
    let fields: Vec<&str> = rest.split_whitespace().collect();
    let state = fields.first()?.chars().next()?;
    // After the comm field: 0=state, 1=ppid, 2=pgrp, 3=session, 19=starttime.
    Some(LinuxStat {
        state,
        ppid: fields.get(1)?.parse::<i32>().ok()?,
        pgrp: fields.get(2)?.parse::<i32>().ok()?,
        session: fields.get(3)?.parse::<i32>().ok()?,
        start_time: fields.get(19)?.parse::<u64>().ok()?,
    })
}

#[cfg(target_os = "linux")]
fn process_start_time(pid: u32) -> Option<u64> {
    read_linux_stat(pid).map(|s| s.start_time)
}

#[cfg(not(target_os = "linux"))]
fn process_start_time(_pid: u32) -> Option<u64> {
    None
}

#[cfg(target_os = "linux")]
fn process_exists_impl(pid: u32) -> bool {
    matches!(read_linux_stat(pid), Some(s) if s.state != 'Z' && s.state != 'X')
}

#[cfg(all(unix, not(target_os = "linux")))]
fn process_exists_impl(pid: u32) -> bool {
    unsafe { libc::kill(pid as i32, 0) == 0 }
}

#[cfg(not(unix))]
fn process_exists_impl(_pid: u32) -> bool {
    false
}

/// All live processes belonging to the tree rooted at `root`: the root itself, its
/// process group, its session (when it is a session leader, as portable-pty makes it),
/// and every descendant by parent link. Excludes zombies.
#[cfg(target_os = "linux")]
fn tree_live_pids_linux(root: i32, include_session: bool) -> Vec<i32> {
    let Ok(entries) = fs::read_dir("/proc") else {
        return Vec::new();
    };
    let mut procs: Vec<(i32, LinuxStat)> = Vec::new();
    for entry in entries.flatten() {
        let Some(pid) = entry.file_name().to_str().and_then(|s| s.parse::<i32>().ok()) else {
            continue;
        };
        if let Some(stat) = read_linux_stat(pid as u32) {
            if stat.state != 'Z' && stat.state != 'X' {
                procs.push((pid, stat));
            }
        }
    }
    let mut included: std::collections::HashSet<i32> = procs
        .iter()
        .filter(|(pid, s)| {
            *pid == root
                || s.pgrp == root
                || (include_session && s.session == root)
        })
        .map(|(pid, _)| *pid)
        .collect();
    loop {
        let mut added = false;
        for (pid, s) in &procs {
            if !included.contains(pid) && included.contains(&s.ppid) {
                included.insert(*pid);
                added = true;
            }
        }
        if !added {
            break;
        }
    }
    included.into_iter().collect()
}

#[cfg(unix)]
fn tree_live_pids(root: i32, include_session: bool) -> Vec<i32> {
    #[cfg(target_os = "linux")]
    {
        tree_live_pids_linux(root, include_session)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let mut out = Vec::new();
        if process_exists_impl(root as u32) {
            out.push(root);
        }
        if include_session && unsafe { libc::kill(-root, 0) == 0 } {
            out.push(-root);
        }
        out
    }
}

#[cfg(unix)]
fn terminate_process(pid: u32, process_group: Option<i32>) -> bool {
    let pid_i = pid as i32;
    let include_session = process_group == Some(pid_i);
    // Snapshot the whole tree before signalling so processes reparented to init
    // after the root dies are still killed.
    let mut known: std::collections::HashSet<i32> =
        tree_live_pids(pid_i, include_session).into_iter().collect();
    if known.is_empty() {
        return true;
    }
    for target in &known {
        unsafe {
            libc::kill(*target, libc::SIGTERM);
        }
    }
    if include_session {
        unsafe {
            libc::kill(-pid_i, libc::SIGTERM);
        }
    }
    let term_deadline = Instant::now() + Duration::from_millis(300);
    loop {
        let alive = tree_live_pids(pid_i, include_session);
        for p in &alive {
            known.insert(*p);
        }
        if known.iter().all(|p| !process_exists_impl(*p as u32)) && alive.is_empty() {
            return true;
        }
        if Instant::now() >= term_deadline {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    for target in &known {
        unsafe {
            libc::kill(*target, libc::SIGKILL);
        }
    }
    if include_session {
        unsafe {
            libc::kill(-pid_i, libc::SIGKILL);
        }
    }
    let kill_deadline = Instant::now() + Duration::from_millis(1500);
    loop {
        let alive = tree_live_pids(pid_i, include_session);
        for p in &alive {
            known.insert(*p);
        }
        let any_alive = known.iter().any(|p| process_exists_impl(*p as u32)) || !alive.is_empty();
        if !any_alive {
            return true;
        }
        if Instant::now() >= kill_deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[cfg(not(unix))]
fn terminate_process(_pid: u32, _process_group: Option<i32>) -> bool {
    // Windows registry termination is not verified here; report false rather than assume.
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_state_dir() -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!("pilcrow-registry-test-{}-{nanos}", std::process::id()))
    }

    #[test]
    fn registry_roundtrip_and_remove() {
        let dir = temp_state_dir();
        let mut registry = ProcessRegistry::load(&dir).unwrap();
        assert!(registry.processes.is_empty());

        registry.register(4242, "sleep 5", 1000);
        registry.save(&dir).unwrap();

        let mut loaded = ProcessRegistry::load(&dir).unwrap();
        assert_eq!(loaded.processes.len(), 1);
        assert_eq!(loaded.processes[0].pid, 4242);
        assert_eq!(loaded.processes[0].command, "sleep 5");
        assert!(loaded.remove(4242));
        assert!(!loaded.remove(4242));
        loaded.save(&dir).unwrap();
        assert!(ProcessRegistry::load(&dir).unwrap().processes.is_empty());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn cleanup_with_skips_recycled_pid() {
        let mut registry = ProcessRegistry {
            processes: vec![
                TrackedProcess {
                    pid: 10,
                    start_time: Some(111),
                    command: "a".into(),
                    owner: None,
                    process_group: None,
                    registered_at_ms: 1,
                },
                TrackedProcess {
                    pid: 20,
                    start_time: Some(222),
                    command: "b".into(),
                    owner: Some("terminal:1:a".into()),
                    process_group: None,
                    registered_at_ms: 1,
                },
            ],
        };
        let mut requested_kills = Vec::new();
        let killed = registry.cleanup_with(
            |pid, recorded| pid == 10 && recorded == Some(111),
            |pid, _pgid| {
                requested_kills.push(pid);
                true
            },
        );
        assert_eq!(killed, vec![10]);
        assert_eq!(requested_kills, vec![10]);
        assert!(registry.processes.is_empty());
    }

    #[test]
    fn cleanup_reports_only_verified_kills() {
        let mut registry = ProcessRegistry {
            processes: vec![
                TrackedProcess {
                    pid: 10,
                    start_time: None,
                    command: "a".into(),
                    owner: None,
                    process_group: None,
                    registered_at_ms: 1,
                },
                TrackedProcess {
                    pid: 11,
                    start_time: None,
                    command: "b".into(),
                    owner: None,
                    process_group: None,
                    registered_at_ms: 1,
                },
            ],
        };
        let killed = registry.cleanup_with(|_, _| true, |pid, _| pid == 10);
        assert_eq!(killed, vec![10]);
        assert!(registry.processes.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn cleanup_kills_tracked_real_process_and_verifies() {
        use std::process::{Command, Stdio};

        let dir = temp_state_dir();
        let mut child = Command::new("sleep")
            .arg("30")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let pid = child.id();
        register_child(&dir, pid, "sleep 30").unwrap();
        assert_eq!(ProcessRegistry::load(&dir).unwrap().processes.len(), 1);

        let killed = cleanup_strays(&dir).unwrap();
        assert_eq!(killed, vec![pid]);
        assert!(!process_exists(pid), "tracked child still alive after cleanup");
        assert!(ProcessRegistry::load(&dir).unwrap().processes.is_empty());

        let mut exited = false;
        for _ in 0..200 {
            if child.try_wait().unwrap().is_some() {
                exited = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(exited, "tracked child was not terminated");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn cleanup_skips_pid_reuse_for_real_process() {
        use std::process::{Command, Stdio};

        let dir = temp_state_dir();
        let mut child = Command::new("sleep")
            .arg("30")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let pid = child.id();
        let mut registry = ProcessRegistry::default();
        // Record a different start time, as if the PID was recycled.
        registry.processes.push(TrackedProcess {
            pid,
            start_time: Some(0),
            command: "sleep 30".into(),
            owner: Some("terminal:9:old".into()),
            process_group: None,
            registered_at_ms: 1,
        });
        registry.save(&dir).unwrap();
        let killed = cleanup_strays(&dir).unwrap();
        assert!(killed.is_empty());
        assert!(process_exists(pid), "recycled PID must not be killed");
        let _ = child.kill();
        let _ = child.wait();
        fs::remove_dir_all(&dir).unwrap();
    }
}

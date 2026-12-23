use crate::now_ms;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TrackedProcess {
    pub pid: u32,
    pub start_time: Option<u64>,
    pub command: String,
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
        self.processes.retain(|p| p.pid != pid);
        self.processes.push(TrackedProcess {
            pid,
            start_time: process_start_time(pid),
            command: command.into(),
            registered_at_ms,
        });
    }

    pub fn remove(&mut self, pid: u32) -> bool {
        let before = self.processes.len();
        self.processes.retain(|p| p.pid != pid);
        before != self.processes.len()
    }

    /// Kill still-live processes this agent registered, then clear the registry.
    /// Uses the recorded process start time to avoid killing a recycled PID.
    pub fn cleanup(&mut self) -> Vec<u32> {
        self.cleanup_with(process_matches, terminate_process)
    }

    pub fn cleanup_with<F, K>(&mut self, mut is_same_process: F, mut kill: K) -> Vec<u32>
    where
        F: FnMut(u32, Option<u64>) -> bool,
        K: FnMut(u32),
    {
        let mut killed = Vec::new();
        for tracked in self.processes.drain(..) {
            if is_same_process(tracked.pid, tracked.start_time) {
                kill(tracked.pid);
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

fn process_matches(pid: u32, recorded_start: Option<u64>) -> bool {
    match recorded_start {
        Some(recorded) => process_start_time(pid) == Some(recorded) && process_exists(pid),
        None => process_exists(pid),
    }
}

#[cfg(target_os = "linux")]
fn read_linux_stat(pid: u32) -> Option<(char, u64)> {
    let raw = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let close = raw.rfind(')')?;
    let rest = raw.get(close + 2..)?;
    let fields: Vec<&str> = rest.split_whitespace().collect();
    let state = fields.first()?.chars().next()?;
    let start_time = fields.get(19)?.parse::<u64>().ok()?;
    Some((state, start_time))
}

#[cfg(target_os = "linux")]
fn process_start_time(pid: u32) -> Option<u64> {
    read_linux_stat(pid).map(|(_, start_time)| start_time)
}

#[cfg(not(target_os = "linux"))]
fn process_start_time(_pid: u32) -> Option<u64> {
    None
}

#[cfg(target_os = "linux")]
fn process_exists(pid: u32) -> bool {
    matches!(read_linux_stat(pid), Some((state, _)) if state != 'Z' && state != 'X')
}

#[cfg(all(unix, not(target_os = "linux")))]
fn process_exists(pid: u32) -> bool {
    unsafe { libc::kill(pid as i32, 0) == 0 }
}

#[cfg(not(unix))]
fn process_exists(_pid: u32) -> bool {
    false
}

#[cfg(unix)]
fn terminate_process(pid: u32) {
    unsafe {
        libc::kill(pid as i32, libc::SIGTERM);
    }
    for _ in 0..100 {
        if !process_exists(pid) {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    unsafe {
        libc::kill(pid as i32, libc::SIGKILL);
    }
}

#[cfg(not(unix))]
fn terminate_process(_pid: u32) {}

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
                    registered_at_ms: 1,
                },
                TrackedProcess {
                    pid: 20,
                    start_time: Some(222),
                    command: "b".into(),
                    registered_at_ms: 1,
                },
            ],
        };
        let mut requested_kills = Vec::new();
        let killed = registry.cleanup_with(
            |pid, recorded| pid == 10 && recorded == Some(111),
            |pid| requested_kills.push(pid),
        );
        assert_eq!(killed, vec![10]);
        assert_eq!(requested_kills, vec![10]);
        assert!(registry.processes.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn cleanup_kills_tracked_real_process() {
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
}

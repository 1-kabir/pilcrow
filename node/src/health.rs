use crate::NODE_VERSION;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

/// Node feature availability reported by `pilcrow-node health`.
pub const NODE_FEATURES: &[&str] = &["terminal", "files", "system", "browser"];

/// Local runtime state written by `pilcrow-node run`. This file has no secrets
/// (no machine key): it holds the pid, versions, connection state and panel URL.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RuntimeHealth {
    pub pid: u32,
    pub version: String,
    pub protocol_version: String,
    pub started_at_ms: u64,
    pub connected: bool,
    pub panel_url: String,
    pub ws_url: String,
    #[serde(default)]
    pub panel_version: Option<String>,
    #[serde(default)]
    pub panel_protocol_version: Option<String>,
    #[serde(default)]
    pub connected_at_ms: Option<u64>,
}

impl RuntimeHealth {
    pub fn new(pid: u32, started_at_ms: u64, panel_url: &str, ws_url: &str) -> Self {
        Self {
            pid,
            version: NODE_VERSION.to_string(),
            protocol_version: crate::protocol::NODE_PROTOCOL_VERSION.to_string(),
            started_at_ms,
            connected: false,
            panel_url: panel_url.to_string(),
            ws_url: ws_url.to_string(),
            panel_version: None,
            panel_protocol_version: None,
            connected_at_ms: None,
        }
    }
}

pub fn health_path(state_dir: &Path) -> PathBuf {
    state_dir.join("node-health.json")
}

pub fn write_health(state_dir: &Path, health: &RuntimeHealth) -> Result<()> {
    fs::create_dir_all(state_dir).with_context(|| format!("creating state dir {}", state_dir.display()))?;
    let path = health_path(state_dir);
    let tmp = path.with_extension("json.tmp");
    let data = serde_json::to_vec_pretty(health)?;
    fs::write(&tmp, &data).with_context(|| format!("writing {}", tmp.display()))?;
    fs::rename(&tmp, &path).with_context(|| format!("renaming to {}", path.display()))?;
    Ok(())
}

pub fn read_health(state_dir: &Path) -> Result<Option<RuntimeHealth>> {
    let path = health_path(state_dir);
    if !path.exists() {
        return Ok(None);
    }
    let raw = fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
    let parsed = serde_json::from_str(&raw).with_context(|| format!("parsing {}", path.display()))?;
    Ok(Some(parsed))
}

#[cfg(unix)]
pub fn pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    let rc = unsafe { libc::kill(pid as i32, 0) };
    if rc == 0 {
        return true;
    }
    std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

#[cfg(not(unix))]
pub fn pid_alive(_pid: u32) -> bool {
    // Windows process liveness check is not implemented here; `health` reports
    // liveness as unknown/false rather than claiming the process is alive.
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::now_ms;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir() -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!("pilcrow-health-test-{}-{nanos}", std::process::id()))
    }

    #[test]
    fn health_roundtrip_and_no_secret_fields() {
        let dir = temp_dir();
        let mut health = RuntimeHealth::new(std::process::id(), now_ms(), "http://localhost:8787", "ws://localhost:8787/node/ws");
        write_health(&dir, &health).unwrap();
        let loaded = read_health(&dir).unwrap().unwrap();
        assert_eq!(loaded, health);
        let raw = fs::read_to_string(health_path(&dir)).unwrap();
        assert!(!raw.contains("machine_key"));
        health.connected = true;
        health.panel_version = Some("0.1.0".into());
        health.panel_protocol_version = Some("1.0".into());
        write_health(&dir, &health).unwrap();
        assert_eq!(read_health(&dir).unwrap().unwrap(), health);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn pid_alive_self_and_missing() {
        assert!(pid_alive(std::process::id()));
        let dir = temp_dir();
        assert!(read_health(&dir).unwrap().is_none());
    }
}

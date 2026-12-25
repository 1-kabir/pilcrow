pub mod backoff;
pub mod browser;
pub mod client;
pub mod credentials;
pub mod enrol;
pub mod files;
pub mod health;
pub mod keys;
pub mod logging;
pub mod protocol;
pub mod registry;
pub mod scrollback;
pub mod shell;
pub mod system;
pub mod terminal;

use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

pub const NODE_VERSION: &str = env!("CARGO_PKG_VERSION");
pub const DEFAULT_SCROLLBACK_LINES: usize = scrollback::DEFAULT_SCROLLBACK_LINES;

pub fn default_state_dir() -> PathBuf {
    if let Ok(dir) = std::env::var("PILCROW_STATE_DIR") {
        if !dir.is_empty() {
            return PathBuf::from(dir);
        }
    }
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    home.join(".pilcrow")
}

pub fn hostname() -> String {
    for path in ["/proc/sys/kernel/hostname", "/etc/hostname"] {
        if let Ok(raw) = std::fs::read_to_string(path) {
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                return trimmed.to_string();
            }
        }
    }
    std::env::var("HOSTNAME")
        .or_else(|_| std::env::var("COMPUTERNAME"))
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "unknown".to_string())
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Credentials {
    pub panel_url: String,
    pub machine_id: String,
    pub machine_key: String,
    pub ws_url: String,
    pub enrolled_at: u64,
}

pub fn credentials_path(state_dir: &Path) -> PathBuf {
    state_dir.join("agent.json")
}

pub fn save_credentials(state_dir: &Path, creds: &Credentials) -> Result<()> {
    fs::create_dir_all(state_dir).with_context(|| format!("creating state dir {}", state_dir.display()))?;
    let path = credentials_path(state_dir);
    let tmp = path.with_extension("json.tmp");
    let data = serde_json::to_vec_pretty(creds)?;
    fs::write(&tmp, &data).with_context(|| format!("writing {}", tmp.display()))?;
    restrict_permissions(&tmp)?;
    fs::rename(&tmp, &path).with_context(|| format!("renaming to {}", path.display()))?;
    restrict_permissions(&path)?;
    Ok(())
}

pub fn load_credentials(state_dir: &Path) -> Result<Credentials> {
    let path = credentials_path(state_dir);
    let raw = fs::read_to_string(&path)
        .with_context(|| format!("reading credentials from {} (run `pilcrow-agent enroll` first)", path.display()))?;
    serde_json::from_str(&raw).with_context(|| format!("parsing {}", path.display()))
}

#[cfg(unix)]
fn restrict_permissions(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))
        .with_context(|| format!("setting permissions on {}", path.display()))
}

#[cfg(not(unix))]
fn restrict_permissions(_path: &Path) -> Result<()> {
    Ok(())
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
        std::env::temp_dir().join(format!("pilcrow-agent-test-{}-{nanos}", std::process::id()))
    }

    #[test]
    fn credentials_roundtrip() {
        let dir = temp_state_dir();
        let creds = Credentials {
            panel_url: "http://localhost:8787".into(),
            machine_id: "m_abc".into(),
            machine_key: "pc_mk_secret".into(),
            ws_url: "ws://localhost:8787/agent/ws".into(),
            enrolled_at: 1_700_000_000_000,
        };
        save_credentials(&dir, &creds).unwrap();
        let loaded = load_credentials(&dir).unwrap();
        assert_eq!(loaded, creds);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(credentials_path(&dir)).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn missing_credentials_error_mentions_enroll() {
        let dir = temp_state_dir();
        let err = load_credentials(&dir).unwrap_err();
        assert!(format!("{err:#}").contains("enroll"));
    }
}

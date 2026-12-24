use crate::credentials::{save_credentials, Credentials};
use crate::{hostname, now_ms, AGENT_VERSION};
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::time::Duration;

#[derive(Serialize)]
struct EnrolRequest<'a> {
    token: &'a str,
    name: &'a str,
    hostname: String,
    os: &'a str,
    agent_version: &'a str,
}

#[derive(Deserialize)]
struct EnrolResponse {
    machine_id: String,
    machine_key: String,
    #[serde(default)]
    ws_url: Option<String>,
}

pub fn derive_ws_url(panel_url: &str) -> String {
    let trimmed = panel_url.trim_end_matches('/');
    if let Some(rest) = trimmed.strip_prefix("https://") {
        format!("wss://{rest}/agent/ws")
    } else if let Some(rest) = trimmed.strip_prefix("http://") {
        format!("ws://{rest}/agent/ws")
    } else if trimmed.starts_with("ws://") || trimmed.starts_with("wss://") {
        format!("{trimmed}/agent/ws")
    } else {
        format!("ws://{trimmed}/agent/ws")
    }
}

pub async fn enroll(
    panel_url: &str,
    token: &str,
    name: &str,
    state_dir: &Path,
) -> Result<Credentials> {
    let base = panel_url.trim_end_matches('/');
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        .build()
        .context("building HTTP client")?;
    let payload = EnrolRequest {
        token,
        name,
        hostname: hostname(),
        os: std::env::consts::OS,
        agent_version: AGENT_VERSION,
    };
    let response = client
        .post(format!("{base}/api/enrol"))
        .json(&payload)
        .send()
        .await
        .with_context(|| format!("contacting panel at {base}"))?;
    let status = response.status();
    let body = response.text().await.unwrap_or_default();
    if !status.is_success() {
        let reason = serde_json::from_str::<serde_json::Value>(&body)
            .ok()
            .and_then(|v| {
                v.get("error")
                    .and_then(|e| e.as_str())
                    .map(|s| s.to_string())
            })
            .unwrap_or_else(|| body.trim().to_string());
        bail!("enrolment failed ({status}): {reason}");
    }
    let parsed: EnrolResponse =
        serde_json::from_str(&body).context("panel returned an invalid enrolment response")?;
    let ws_url = parsed
        .ws_url
        .filter(|u| !u.is_empty())
        .unwrap_or_else(|| derive_ws_url(panel_url));
    let creds = Credentials {
        panel_url: base.to_string(),
        machine_id: parsed.machine_id,
        machine_key: parsed.machine_key,
        ws_url,
        enrolled_at: now_ms(),
    };
    save_credentials(state_dir, &creds)?;
    Ok(creds)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn derives_ws_url_from_panel_url() {
        assert_eq!(
            derive_ws_url("http://localhost:8787"),
            "ws://localhost:8787/agent/ws"
        );
        assert_eq!(
            derive_ws_url("http://localhost:8787/"),
            "ws://localhost:8787/agent/ws"
        );
        assert_eq!(
            derive_ws_url("https://panel.example.com"),
            "wss://panel.example.com/agent/ws"
        );
        assert_eq!(
            derive_ws_url("wss://panel.example.com"),
            "wss://panel.example.com/agent/ws"
        );
    }
}

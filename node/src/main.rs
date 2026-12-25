use anyhow::{anyhow, Context, Result};
use clap::{Parser, Subcommand};
use pilcrow_node::protocol::{protocol_compatible, NODE_PROTOCOL_VERSION};
use pilcrow_node::{client, credentials, default_state_dir, enrol, health, logging, now_ms, registry};
use std::path::PathBuf;
use std::time::Duration;

#[derive(Parser, Debug)]
#[command(name = "pilcrow-node", version, about = "Pilcrow machine node")]
struct Cli {
    /// Directory for node credentials, health and stray-process registry
    #[arg(long, env = "PILCROW_STATE_DIR", global = true)]
    state_dir: Option<PathBuf>,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// Exchange a one-time enrolment token and save machine credentials
    Enroll {
        /// Panel base URL (http:// or https://)
        #[arg(long, env = "PILCROW_PANEL_URL")]
        panel: String,
        /// One-time enrolment token from the panel
        #[arg(long)]
        token: String,
        /// Display name for this machine
        #[arg(long, env = "PILCROW_NODE_NAME")]
        name: String,
    },
    /// Connect to the panel, sending heartbeats and reconnecting with backoff
    Run,
    /// Show saved node identity (without the machine key)
    Status,
    /// Check node and panel version/protocol health, liveness and connection state
    Health {
        /// Print machine-readable JSON
        #[arg(long)]
        json: bool,
    },
    /// Spawn a tracked child process; it is registered as a stray until it exits
    Spawn {
        #[arg(last = true, required = true)]
        command: Vec<String>,
    },
    /// Kill processes left behind in the registry and clear it
    CleanupStrays,
}

fn state_dir(cli: &Cli) -> Result<PathBuf> {
    let dir = cli.state_dir.clone().unwrap_or_else(default_state_dir);
    if dir.as_os_str().is_empty() {
        return Err(anyhow!("PILCROW_STATE_DIR must not be empty"));
    }
    Ok(dir)
}

async fn node_health(dir: &PathBuf, json: bool) -> Result<bool> {
    let Some(current) = health::read_health(dir)? else {
        let out = serde_json::json!({
            "ok": false,
            "status": "not_running",
            "state_dir": dir.display().to_string(),
            "message": "no node-health.json; is `pilcrow-node run` running with this state dir?",
        });
        if json {
            println!("{}", serde_json::to_string_pretty(&out)?);
        } else {
            println!("node: not running ({})", dir.display());
        }
        return Ok(false);
    };
    let alive = health::pid_alive(current.pid);
    let uptime_ms = now_ms().saturating_sub(current.started_at_ms);
    let base = current.panel_url.trim_end_matches('/').to_string();
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(2))
        .build()
        .context("building HTTP client")?;
    let mut panel_reachable = false;
    let mut panel_version: Option<String> = None;
    let mut panel_protocol: Option<String> = None;
    let mut panel_error: Option<String> = None;
    match client.get(format!("{base}/healthz")).send().await {
        Ok(resp) if resp.status().is_success() => match resp.json::<serde_json::Value>().await {
            Ok(value) => {
                panel_reachable = true;
                panel_version = value
                    .get("version")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string());
                panel_protocol = value
                    .get("protocol_version")
                    .and_then(|v| v.as_str())
                    .map(|s| s.to_string());
            }
            Err(err) => panel_error = Some(format!("invalid panel health JSON: {err}")),
        },
        Ok(resp) => panel_error = Some(format!("panel /healthz returned HTTP {}", resp.status())),
        Err(err) => panel_error = Some(format!("panel unreachable at {base}: {err}")),
    }
    let compatible = panel_protocol
        .as_deref()
        .map(protocol_compatible)
        .unwrap_or(false);
    let ok = alive && current.connected && panel_reachable && compatible;
    let status = if ok {
        "ok"
    } else if !alive {
        "process_not_alive"
    } else if !current.connected {
        "disconnected"
    } else if !panel_reachable {
        "panel_unreachable"
    } else {
        "protocol_mismatch"
    };
    let out = serde_json::json!({
        "ok": ok,
        "status": status,
        "pid": current.pid,
        "process_alive": alive,
        "connected": current.connected,
        "version": current.version,
        "protocol_version": current.protocol_version,
        "supported_protocol_majors": [NODE_PROTOCOL_VERSION.split('.').next().unwrap_or("1")],
        "uptime_ms": uptime_ms,
        "started_at_ms": current.started_at_ms,
        "state_dir": dir.display().to_string(),
        "panel_url": current.panel_url,
        "ws_url": current.ws_url,
        "panel": {
            "reachable": panel_reachable,
            "version": panel_version,
            "protocol_version": panel_protocol,
            "compatible": compatible,
            "error": panel_error,
        },
        "features": health::NODE_FEATURES,
    });
    if json {
        println!("{}", serde_json::to_string_pretty(&out)?);
    } else {
        println!("status: {}", if ok { "ok" } else { status });
        println!("pid: {} alive={}", current.pid, alive);
        println!("node: {} (protocol {})", current.version, current.protocol_version);
        println!("connected: {}", current.connected);
        println!("uptime_ms: {uptime_ms}");
        println!("panel_url: {}", current.panel_url);
        println!(
            "panel: reachable={} version={} protocol_version={} compatible={}",
            panel_reachable,
            panel_version.as_deref().unwrap_or("unknown"),
            panel_protocol.as_deref().unwrap_or("unknown"),
            compatible
        );
        if let Some(err) = panel_error {
            println!("panel_error: {err}");
        }
        println!("features: {}", health::NODE_FEATURES.join(","));
    }
    Ok(ok)
}

#[tokio::main]
async fn main() -> Result<()> {
    logging::init_from_env()?;
    let cli = Cli::parse();
    let dir = state_dir(&cli)?;

    match cli.command {
        Command::Enroll { panel, token, name } => {
            let panel = panel.trim();
            if !(panel.starts_with("http://") || panel.starts_with("https://")) {
                return Err(anyhow!(
                    "--panel must start with http:// or https:// (got \"{}\")",
                    panel
                ));
            }
            if name.trim().is_empty() {
                return Err(anyhow!("--name must not be empty"));
            }
            let creds = enrol::enroll(panel, &token, &name, &dir).await?;
            println!("enrolled machine {}", creds.machine_id);
            println!("credentials saved to {}", credentials::credentials_path(&dir).display());
            println!("connect url: {}", creds.ws_url);
        }
        Command::Run => {
            let creds = credentials::load_credentials(&dir)?;
            println!(
                "starting node {} for machine {} -> {}",
                env!("CARGO_PKG_VERSION"),
                creds.machine_id,
                creds.ws_url
            );
            client::run(&creds, &dir).await?;
        }
        Command::Status => {
            let creds = credentials::load_credentials(&dir)?;
            println!("machine_id: {}", creds.machine_id);
            println!("panel_url: {}", creds.panel_url);
            println!("ws_url: {}", creds.ws_url);
            println!("enrolled_at: {}", creds.enrolled_at);
            println!("machine_key: <stored in {}>", credentials::credentials_path(&dir).display());
        }
        Command::Health { json } => {
            let ok = node_health(&dir, json).await?;
            if !ok {
                std::process::exit(1);
            }
        }
        Command::Spawn { command } => {
            let program = command
                .first()
                .ok_or_else(|| anyhow!("spawn requires a command"))?;
            let args = &command[1..];
            let mut child = tokio::process::Command::new(program)
                .args(args)
                .spawn()
                .with_context(|| format!("spawning {program}"))?;
            let pid = child.id().ok_or_else(|| anyhow!("child has no pid"))?;
            let display = command.join(" ");
            registry::register_child(&dir, pid, &display)?;
            println!("spawned pid {pid} ({display})");
            let status = child.wait().await.context("waiting for child")?;
            registry::deregister_child(&dir, pid)?;
            println!("child exited: {status}");
        }
        Command::CleanupStrays => {
            let mut registry = registry::ProcessRegistry::load(&dir)?;
            let killed = registry.cleanup();
            registry.save(&dir)?;
            if killed.is_empty() {
                println!("no stray processes");
            } else {
                println!("killed stray processes: {killed:?}");
            }
        }
    }
    Ok(())
}

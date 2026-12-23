use anyhow::{anyhow, Context, Result};
use clap::{Parser, Subcommand};
use pilcrow_agent::{client, credentials, default_state_dir, enrol, registry};
use std::path::PathBuf;

#[derive(Parser, Debug)]
#[command(name = "pilcrow-agent", version, about = "Pilcrow machine agent")]
struct Cli {
    /// Directory for agent credentials and the stray-process registry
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
        #[arg(long)]
        panel: String,
        /// One-time enrolment token from the panel
        #[arg(long)]
        token: String,
        /// Display name for this machine
        #[arg(long)]
        name: String,
    },
    /// Connect to the panel, sending heartbeats and reconnecting with backoff
    Run,
    /// Show saved agent identity (without the machine key)
    Status,
    /// Spawn a tracked child process; it is registered as a stray until it exits
    Spawn {
        #[arg(last = true, required = true)]
        command: Vec<String>,
    },
    /// Kill processes left behind in the registry and clear it
    CleanupStrays,
}

fn state_dir(cli: &Cli) -> PathBuf {
    cli.state_dir.clone().unwrap_or_else(default_state_dir)
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let dir = state_dir(&cli);

    match cli.command {
        Command::Enroll { panel, token, name } => {
            let creds = enrol::enroll(&panel, &token, &name, &dir).await?;
            println!("enrolled machine {}", creds.machine_id);
            println!("credentials saved to {}", credentials::credentials_path(&dir).display());
            println!("connect url: {}", creds.ws_url);
        }
        Command::Run => {
            let creds = credentials::load_credentials(&dir)?;
            println!(
                "starting agent {} for machine {} -> {}",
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

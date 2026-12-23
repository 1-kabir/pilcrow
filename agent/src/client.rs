use crate::backoff::Backoff;
use crate::credentials::Credentials;
use crate::protocol::{AgentMessage, PanelMessage};
use crate::{hostname, now_ms, registry, AGENT_VERSION};
use anyhow::{anyhow, Context, Result};
use futures_util::{SinkExt, StreamExt};
use std::path::Path;
use std::time::{Duration, Instant};
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::Message;

const DEFAULT_HEARTBEAT_MS: u64 = 10_000;
const BACKOFF_BASE_MS: u64 = 500;
const BACKOFF_MAX_MS: u64 = 30_000;

pub async fn run(creds: &Credentials, state_dir: &Path) -> Result<()> {
    if let Err(err) = registry::cleanup_strays(state_dir) {
        eprintln!("warning: stray process cleanup failed: {err:#}");
    }
    let mut backoff = Backoff::new(BACKOFF_BASE_MS, BACKOFF_MAX_MS);
    let shutdown = tokio::signal::ctrl_c();
    tokio::pin!(shutdown);

    loop {
        let result = tokio::select! {
            _ = &mut shutdown => {
                eprintln!("agent shutting down");
                break;
            }
            res = connect_and_serve(creds, &mut backoff) => res,
        };
        if let Err(err) = result {
            eprintln!("agent connection ended: {err:#}");
        }
        let delay = backoff.next_delay();
        eprintln!("reconnecting in {}ms (attempt {})", delay.as_millis(), backoff.attempt());
        tokio::select! {
            _ = &mut shutdown => {
                eprintln!("agent shutting down");
                break;
            }
            _ = tokio::time::sleep(delay) => {}
        }
    }

    if let Err(err) = registry::cleanup_strays(state_dir) {
        eprintln!("warning: stray process cleanup failed: {err:#}");
    }
    Ok(())
}

async fn connect_and_serve(creds: &Credentials, backoff: &mut Backoff) -> Result<()> {
    let mut request = creds
        .ws_url
        .as_str()
        .into_client_request()
        .with_context(|| format!("invalid websocket url {}", creds.ws_url))?;
    request.headers_mut().insert(
        "x-pilcrow-machine-id",
        HeaderValue::from_str(&creds.machine_id).context("invalid machine id header")?,
    );
    request.headers_mut().insert(
        "authorization",
        HeaderValue::from_str(&format!("Bearer {}", creds.machine_key))
            .context("invalid authorization header")?,
    );

    let (ws, _response) = connect_async(request)
        .await
        .with_context(|| format!("connecting to {}", creds.ws_url))?;
    backoff.reset();
    eprintln!("agent connected to {}", creds.ws_url);

    let (mut write, mut read) = ws.split();

    let hello = AgentMessage::Hello {
        agent_version: AGENT_VERSION.to_string(),
        hostname: hostname(),
        os: std::env::consts::OS.to_string(),
    };
    write
        .send(Message::Text(serde_json::to_string(&hello)?.into()))
        .await
        .context("sending hello")?;

    let mut heartbeat_interval = Duration::from_millis(DEFAULT_HEARTBEAT_MS);

    // Wait briefly for the welcome frame so we can honour the panel's interval.
    match tokio::time::timeout(Duration::from_secs(5), read.next()).await {
        Ok(Some(Ok(Message::Text(text)))) => {
            match serde_json::from_str::<PanelMessage>(text.as_str()) {
                Ok(PanelMessage::Welcome {
                    heartbeat_interval_ms,
                    ..
                }) => {
                    if let Some(ms) = heartbeat_interval_ms {
                        if ms >= 50 {
                            heartbeat_interval = Duration::from_millis(ms);
                        }
                    }
                }
                Ok(other) => handle_panel_message(other),
                Err(err) => eprintln!("ignoring unexpected greeting frame: {err}"),
            }
        }
        Ok(Some(Ok(Message::Close(_)))) | Ok(None) => {
            return Err(anyhow!("panel closed connection during handshake"));
        }
        Ok(Some(Ok(_))) => {}
        Ok(Some(Err(err))) => return Err(anyhow!("websocket error during handshake: {err}")),
        Err(_) => eprintln!("warning: no welcome frame received, using default heartbeat interval"),
    }

    let mut ticker = tokio::time::interval(heartbeat_interval);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    ticker.tick().await;

    let mut last_rx = Instant::now();
    let stale_after = heartbeat_interval * 3;

    loop {
        tokio::select! {
            _ = ticker.tick() => {
                if last_rx.elapsed() > stale_after {
                    return Err(anyhow!(
                        "no response from panel for {}ms",
                        stale_after.as_millis()
                    ));
                }
                let heartbeat = AgentMessage::Heartbeat { ts: now_ms() };
                write
                    .send(Message::Text(serde_json::to_string(&heartbeat)?.into()))
                    .await
                    .context("sending heartbeat")?;
            }
            frame = read.next() => {
                match frame {
                    Some(Ok(Message::Text(text))) => {
                        last_rx = Instant::now();
                        match serde_json::from_str::<PanelMessage>(text.as_str()) {
                            Ok(msg) => handle_panel_message(msg),
                            Err(err) => eprintln!("ignoring unrecognised panel message: {err}"),
                        }
                    }
                    Some(Ok(Message::Ping(payload))) => {
                        write.send(Message::Pong(payload)).await.context("sending pong")?;
                    }
                    Some(Ok(Message::Pong(_))) => {
                        last_rx = Instant::now();
                    }
                    Some(Ok(Message::Close(_))) | None => {
                        return Err(anyhow!("panel closed connection"));
                    }
                    Some(Ok(_)) => {}
                    Some(Err(err)) => {
                        return Err(anyhow!("websocket read failed: {err}"));
                    }
                }
            }
        }
    }
}

fn handle_panel_message(msg: PanelMessage) {
    match msg {
        PanelMessage::Welcome { machine_id, .. } => {
            eprintln!("panel welcomed machine {machine_id}");
        }
        PanelMessage::HelloAck | PanelMessage::HeartbeatAck { .. } => {}
        PanelMessage::Error { message } => eprintln!("panel reported error: {message}"),
    }
}

use crate::backoff::Backoff;
use crate::browser::{BrowserService, BrowserSession};
use crate::credentials::Credentials;
use crate::files::{self, FileConnection, FileOut};
use crate::health;
use crate::protocol::{
    decode_binary_frame, encode_binary_frame, protocol_compatible, NodeMessage, PanelMessage,
    FRAME_INPUT, FRAME_OUTPUT, FRAME_SCROLLBACK, NODE_PROTOCOL_VERSION,
};
use crate::registry;
use crate::system::{SystemService, SystemSession};
use crate::terminal::{TerminalEvent, TerminalManager};
use crate::{
    hostname, log_debug, log_error, log_info, log_warn, now_ms, DEFAULT_SCROLLBACK_LINES,
    NODE_VERSION,
};
use anyhow::{anyhow, Context, Result};
use futures_util::{SinkExt, StreamExt};
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::Message;

// Spec pilcrow-01: heartbeat every 15s; reconnect backoff 1s doubling to 60s.
const DEFAULT_HEARTBEAT_MS: u64 = 15_000;
const BACKOFF_BASE_MS: u64 = 1_000;
const BACKOFF_MAX_MS: u64 = 60_000;

/// Fatal auth rejection: the panel revoked or rejected this machine key.
/// The reconnect loop stops instead of retrying forever.
#[derive(Debug)]
struct MachineKeyRevoked;

impl std::fmt::Display for MachineKeyRevoked {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "machine key was revoked or rejected by the panel")
    }
}

impl std::error::Error for MachineKeyRevoked {}

/// Fatal protocol mismatch: fail loudly and stop, instead of degrading silently
/// or retrying forever against an incompatible panel.
#[derive(Debug)]
struct ProtocolMismatch(String);

impl std::fmt::Display for ProtocolMismatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::error::Error for ProtocolMismatch {}

pub async fn run(creds: &Credentials, state_dir: &Path) -> Result<()> {
    if let Err(err) = registry::cleanup_strays(state_dir) {
        log_warn!("warning: stray process cleanup failed: {err:#}");
    }
    if let Err(err) = files::cleanup_zip_tmp(state_dir) {
        log_warn!("warning: zip temp cleanup failed: {err:#}");
    }
    // Terminal sessions live here, outside any panel connection, so they survive
    // panel disconnects and reconnects.
    let terminals = TerminalManager::with_state_dir(
        DEFAULT_SCROLLBACK_LINES,
        Some(state_dir.to_path_buf()),
    );
    // System metrics/process sampling is lazy: nothing runs unless a panel
    // subscription is active.
    let system = Arc::new(SystemService::new());
    // Browser instances live across panel connections; only an explicit close
    // (or node shutdown) ends a launched browser tree.
    let browser = Arc::new(BrowserService::new(Some(state_dir.to_path_buf())));
    let mut backoff = Backoff::new(BACKOFF_BASE_MS, BACKOFF_MAX_MS);
    let started_at_ms = now_ms();
    let mut health_state = health::RuntimeHealth::new(
        std::process::id(),
        started_at_ms,
        &creds.panel_url,
        &creds.ws_url,
    );
    if let Err(err) = health::write_health(state_dir, &health_state) {
        log_warn!("warning: could not write node health file: {err:#}");
    }
    #[cfg(unix)]
    let shutdown = async {
        let mut term = match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(signal) => signal,
            Err(err) => {
                log_warn!("warning: could not install SIGTERM handler: {err}");
                let _ = tokio::signal::ctrl_c().await;
                return;
            }
        };
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = term.recv() => {}
        }
    };
    #[cfg(not(unix))]
    let shutdown = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    tokio::pin!(shutdown);
    let mut fatal: Option<anyhow::Error> = None;

    loop {
        let result = tokio::select! {
            _ = &mut shutdown => {
                log_info!("node shutting down");
                break;
            }
            res = connect_and_serve(
                creds,
                &mut backoff,
                &terminals,
                &system,
                &browser,
                &mut health_state,
                state_dir,
            ) => res,
        };
        health_state.connected = false;
        if let Err(err) = health::write_health(state_dir, &health_state) {
            log_warn!("warning: could not write node health file: {err:#}");
        }
        if let Err(err) = result {
            if err.downcast_ref::<MachineKeyRevoked>().is_some() {
                log_error!(
                    "machine key was revoked or rejected by the panel (HTTP 401); stopping reconnect loop"
                );
                break;
            }
            if let Some(mismatch) = err.downcast_ref::<ProtocolMismatch>() {
                log_error!("protocol mismatch: {}", mismatch.0);
                fatal = Some(anyhow!("protocol mismatch: {}", mismatch.0));
                break;
            }
            log_error!("node connection ended: {err:#}");
        }
        let delay = backoff.next_delay();
        log_info!("reconnecting in {}ms (attempt {})", delay.as_millis(), backoff.attempt());
        tokio::select! {
            _ = &mut shutdown => {
                log_info!("node shutting down");
                break;
            }
            _ = tokio::time::sleep(delay) => {}
        }
    }

    terminals.close_all();
    browser.shutdown().await;
    if let Err(err) = registry::cleanup_strays(state_dir) {
        log_warn!("warning: stray process cleanup failed: {err:#}");
    }
    let _ = std::fs::remove_file(health::health_path(state_dir));
    if let Some(err) = fatal {
        return Err(err);
    }
    Ok(())
}

async fn connect_and_serve(
    creds: &Credentials,
    backoff: &mut Backoff,
    terminals: &TerminalManager,
    system: &Arc<SystemService>,
    browser: &Arc<BrowserService>,
    health_state: &mut health::RuntimeHealth,
    state_dir: &Path,
) -> Result<()> {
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
    request
        .headers_mut()
        .insert("x-pilcrow-protocol", HeaderValue::from_static(NODE_PROTOCOL_VERSION));

    let (ws, _response) = match connect_async(request).await {
        Ok(v) => v,
        Err(tokio_tungstenite::tungstenite::Error::Http(resp))
            if resp.status().as_u16() == 401 =>
        {
            return Err(anyhow!(MachineKeyRevoked));
        }
        Err(tokio_tungstenite::tungstenite::Error::Http(resp))
            if resp.status().as_u16() == 426 =>
        {
            return Err(anyhow!(ProtocolMismatch(format!(
                "panel rejected node protocol {NODE_PROTOCOL_VERSION} with HTTP 426; upgrade panel and node so protocol majors match"
            ))));
        }
        Err(err) => {
            return Err(err).with_context(|| format!("connecting to {}", creds.ws_url));
        }
    };
    backoff.reset();
    log_info!("node connected to {}", creds.ws_url);

    let (mut write, mut read) = ws.split();
    // File transfers (range reads, folder zips) live for this connection only.
    // Temp zip files are removed when the connection ends.
    let mut file_conn = FileConnection::new(state_dir.to_path_buf());
    // Bounded queue: a slow panel must never grow node memory without limit.
    let (ws_tx, mut ws_rx) = mpsc::channel::<Message>(1024);
    let writer_task = tokio::spawn(async move {
        while let Some(msg) = ws_rx.recv().await {
            if write.send(msg).await.is_err() {
                break;
            }
        }
    });

    send_node_message(
        &ws_tx,
        &NodeMessage::Hello {
            node_version: NODE_VERSION.to_string(),
            hostname: hostname(),
            os: std::env::consts::OS.to_string(),
            protocol_version: NODE_PROTOCOL_VERSION.to_string(),
        },
    )?;

    let mut heartbeat_interval = Duration::from_millis(DEFAULT_HEARTBEAT_MS);

    // Wait briefly for the welcome frame so we can check protocol compatibility
    // and honour the panel's interval.
    match tokio::time::timeout(Duration::from_secs(5), read.next()).await {
        Ok(Some(Ok(Message::Text(text)))) => {
            match serde_json::from_str::<PanelMessage>(text.as_str()) {
                Ok(PanelMessage::Welcome {
                    machine_id,
                    heartbeat_interval_ms,
                    protocol_version,
                    panel_version,
                }) => {
                    let panel_protocol = protocol_version.unwrap_or_default();
                    if !protocol_compatible(&panel_protocol) {
                        writer_task.abort();
                        let offered = if panel_protocol.is_empty() {
                            "missing"
                        } else {
                            panel_protocol.as_str()
                        };
                        return Err(anyhow!(ProtocolMismatch(format!(
                            "panel protocol version \"{offered}\" is not compatible with node protocol {NODE_PROTOCOL_VERSION}; upgrade panel and node so protocol majors match"
                        ))));
                    }
                    health_state.connected = true;
                    health_state.panel_version = panel_version.clone();
                    health_state.panel_protocol_version = Some(panel_protocol);
                    health_state.connected_at_ms = Some(now_ms());
                    if let Err(err) = health::write_health(state_dir, health_state) {
                        log_warn!("warning: could not write node health file: {err:#}");
                    }
                    log_info!(
                        "panel welcomed machine {machine_id} (panel {}, protocol {})",
                        panel_version.as_deref().unwrap_or("unknown"),
                        health_state.panel_protocol_version.as_deref().unwrap_or("unknown")
                    );
                    if let Some(ms) = heartbeat_interval_ms {
                        if ms >= 50 {
                            heartbeat_interval = Duration::from_millis(ms);
                        }
                    }
                }
                Ok(other) => log_warn!("ignoring non-welcome greeting frame: {other:?}"),
                Err(err) => log_warn!("ignoring unexpected greeting frame: {err}"),
            }
        }
        Ok(Some(Ok(Message::Close(_)))) | Ok(None) => {
            writer_task.abort();
            return Err(anyhow!("panel closed connection during handshake"));
        }
        Ok(Some(Ok(_))) => {}
        Ok(Some(Err(err))) => {
            writer_task.abort();
            return Err(anyhow!("websocket error during handshake: {err}"));
        }
        Err(_) => {
            writer_task.abort();
            return Err(anyhow!(ProtocolMismatch(
                "panel did not send a protocol welcome frame; upgrade panel and node so protocol versions match".to_string()
            )));
        }
    }

    // Tell the panel which sessions already exist (including after a reconnect).
    send_node_message(
        &ws_tx,
        &NodeMessage::TerminalSync {
            sessions: terminals.list(),
        },
    )?;
    // Report sessions lost to a node restart honestly, once the panel has them.
    let lost = terminals.lost_reports();
    if !lost.is_empty() {
        send_node_message(&ws_tx, &NodeMessage::TerminalLost { sessions: lost })?;
        terminals.clear_lost_reports();
    }
    // Report the current browser state so a reconnecting panel knows whether a
    // browser is still running (with its tabs) after a disconnect.
    send_node_message(
        &ws_tx,
        &NodeMessage::BrowserStatusResult {
            request_id: None,
            session: browser.status().await,
        },
    )?;

    let event_tx = ws_tx.clone();
    let mut events_rx = terminals.subscribe_events();
    let events_task: JoinHandle<()> = tokio::spawn(async move {
        loop {
            match events_rx.recv().await {
                Ok(TerminalEvent::Exited {
                    session_id,
                    exit_code,
                }) => {
                    let _ = send_node_message(
                        &event_tx,
                        &NodeMessage::TerminalExited {
                            session_id,
                            exit_code,
                        },
                    );
                }
                Ok(TerminalEvent::Closed { session_id }) => {
                    let _ = send_node_message(&event_tx, &NodeMessage::TerminalClosed { session_id });
                }
                Ok(TerminalEvent::Created(_)) => {}
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            }
        }
    });

    let mut attach_tasks: HashMap<u32, JoinHandle<()>> = HashMap::new();
    let mut system_session = SystemSession::new();
    let mut browser_session = BrowserSession::start(browser.clone(), ws_tx.clone());
    let mut ticker = tokio::time::interval(heartbeat_interval);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    ticker.tick().await;

    let mut last_rx = Instant::now();
    let stale_after = heartbeat_interval * 3;

    let result: Result<()> = loop {
        tokio::select! {
            _ = ticker.tick() => {
                if last_rx.elapsed() > stale_after {
                    break Err(anyhow!(
                        "no response from panel for {}ms",
                        stale_after.as_millis()
                    ));
                }
                let heartbeat = NodeMessage::Heartbeat { ts: now_ms() };
                if let Err(err) = send_node_message(&ws_tx, &heartbeat) {
                    break Err(err);
                }
            }
            frame = read.next() => {
                match frame {
                    Some(Ok(Message::Text(text))) => {
                        last_rx = Instant::now();
                        match serde_json::from_str::<PanelMessage>(text.as_str()) {
                            Ok(msg) => {
                                handle_panel_message(
                                    msg,
                                    terminals,
                                    &mut file_conn,
                                    &ws_tx,
                                    &mut attach_tasks,
                                    system,
                                    &mut system_session,
                                    &browser_session,
                                );
                            }
                            Err(err) => log_warn!("ignoring unrecognised panel message: {err}"),
                        }
                    }
                    Some(Ok(Message::Binary(data))) => {
                        last_rx = Instant::now();
                        handle_binary_from_panel(&data, terminals, &ws_tx);
                    }
                    Some(Ok(Message::Ping(payload))) => {
                        let _ = ws_tx.try_send(Message::Pong(payload));
                    }
                    Some(Ok(Message::Pong(_))) => {
                        last_rx = Instant::now();
                    }
                    Some(Ok(Message::Close(frame))) => {
                        if let Some(cf) = frame {
                            if u16::from(cf.code) == 4001 {
                                break Err(anyhow!(MachineKeyRevoked));
                            }
                            if u16::from(cf.code) == 4002 {
                                break Err(anyhow!(ProtocolMismatch(
                                    "panel rejected node hello (close 4002): protocol_version_mismatch".to_string()
                                )));
                            }
                        }
                        break Err(anyhow!("panel closed connection"));
                    }
                    None => {
                        break Err(anyhow!("panel closed connection"));
                    }
                    Some(Ok(_)) => {}
                    Some(Err(err)) => {
                        break Err(anyhow!("websocket read failed: {err}"));
                    }
                }
            }
        }
    };

    events_task.abort();
    system_session.stop();
    browser_session.stop().await;
    for (_, task) in attach_tasks {
        task.abort();
    }
    file_conn.cleanup();
    drop(ws_tx);
    writer_task.abort();
    result
}

fn send_node_message(
    ws_tx: &mpsc::Sender<Message>,
    msg: &NodeMessage,
) -> Result<()> {
    let text = serde_json::to_string(msg)?;
    ws_tx
        .try_send(Message::Text(text.into()))
        .map_err(|_| anyhow!("panel send queue closed or full"))
}

fn send_terminal_error(
    ws_tx: &mpsc::Sender<Message>,
    request_id: Option<String>,
    attach_id: Option<String>,
    session_id: Option<u32>,
    error: String,
) {
    let _ = send_node_message(
        ws_tx,
        &NodeMessage::TerminalError {
            request_id,
            attach_id,
            session_id,
            error,
        },
    );
}

fn handle_binary_from_panel(
    data: &[u8],
    terminals: &TerminalManager,
    ws_tx: &mpsc::Sender<Message>,
) {
    let Some(frame) = decode_binary_frame(data) else {
        return;
    };
    if frame.kind == FRAME_INPUT {
        if let Err(error) = terminals.write(frame.session_id, &frame.payload) {
            send_terminal_error(ws_tx, None, None, Some(frame.session_id), error);
        }
    }
}

fn handle_panel_message(
    msg: PanelMessage,
    terminals: &TerminalManager,
    file_conn: &mut FileConnection,
    ws_tx: &mpsc::Sender<Message>,
    attach_tasks: &mut HashMap<u32, JoinHandle<()>>,
    system: &Arc<SystemService>,
    system_session: &mut SystemSession,
    browser_session: &BrowserSession,
) {
    if files::is_file_message(&msg) {
        for out in files::handle_file_message(msg, file_conn) {
            match out {
                FileOut::Text(node_msg) => {
                    let _ = send_node_message(ws_tx, &node_msg);
                }
                FileOut::Binary(bytes) => {
                    let _ = ws_tx.try_send(Message::Binary(bytes.into()));
                }
            }
        }
        return;
    }
    // Browser commands go to the per-connection actor; input has a priority
    // channel and frames never enter this queue.
    let Some(msg) = browser_session.route(msg) else {
        return;
    };
    match msg {
        PanelMessage::Welcome { machine_id, .. } => {
            log_debug!("panel welcomed machine {machine_id}");
        }
        PanelMessage::HelloAck | PanelMessage::HeartbeatAck { .. } => {}
        PanelMessage::Error { message } => log_error!("panel reported error: {message}"),
        PanelMessage::TerminalCreate {
            request_id,
            name,
            shell,
            cols,
            rows,
        } => match terminals.create(name.as_deref(), shell.as_deref(), cols, rows) {
            Ok(session) => {
                let _ = send_node_message(
                    ws_tx,
                    &NodeMessage::TerminalCreated {
                        request_id,
                        attach_id: None,
                        session,
                    },
                );
            }
            Err(error) => send_terminal_error(ws_tx, request_id, None, None, error),
        },
        PanelMessage::TerminalAttach {
            session_id,
            attach_id,
        } => match terminals.attach(session_id) {
            Ok((info, scrollback, last_seq, mut rx)) => {
                if !scrollback.is_empty() {
                    let frame = encode_binary_frame(FRAME_SCROLLBACK, session_id, &scrollback);
                    let _ = ws_tx.try_send(Message::Binary(frame.into()));
                }
                let _ = send_node_message(
                    ws_tx,
                    &NodeMessage::TerminalAttached {
                        session_id,
                        attach_id,
                        state: info.state.clone(),
                        exit_code: info.exit_code,
                        cols: info.cols,
                        rows: info.rows,
                    },
                );
                if info.state == "running" && !attach_tasks.contains_key(&session_id) {
                    let tx = ws_tx.clone();
                    let task = tokio::spawn(async move {
                        loop {
                            match rx.recv().await {
                                Ok(chunk) => {
                                    if chunk.seq <= last_seq {
                                        continue;
                                    }
                                    let frame = encode_binary_frame(
                                        FRAME_OUTPUT,
                                        session_id,
                                        &chunk.data,
                                    );
                                    // Await bounded queue space so output applies backpressure
                                    // instead of growing memory.
                                    if tx.send(Message::Binary(frame.into())).await.is_err() {
                                        break;
                                    }
                                }
                                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                            }
                        }
                    });
                    attach_tasks.insert(session_id, task);
                }
            }
            Err(error) => send_terminal_error(ws_tx, None, attach_id, Some(session_id), error),
        },
        PanelMessage::TerminalDetach { session_id } => {
            if let Some(task) = attach_tasks.remove(&session_id) {
                task.abort();
            }
        }
        PanelMessage::TerminalResize {
            session_id,
            cols,
            rows,
        } => {
            if let Err(error) = terminals.resize(session_id, cols, rows) {
                send_terminal_error(ws_tx, None, None, Some(session_id), error);
            }
        }
        PanelMessage::TerminalClose { session_id } => {
            if let Some(task) = attach_tasks.remove(&session_id) {
                task.abort();
            }
            if let Err(error) = terminals.close(session_id) {
                send_terminal_error(ws_tx, None, None, Some(session_id), error);
            }
        }
        PanelMessage::TerminalRename {
            request_id,
            session_id,
            name,
        } => match terminals.rename(session_id, &name) {
            Ok(info) => {
                let _ = send_node_message(
                    ws_tx,
                    &NodeMessage::TerminalRenamed {
                        request_id,
                        session_id,
                        name: info.name,
                    },
                );
            }
            Err(error) => {
                send_terminal_error(ws_tx, request_id, None, Some(session_id), error)
            }
        },
        PanelMessage::TerminalKey { session_id, key } => {
            if let Err(error) = terminals.send_key(session_id, &key) {
                send_terminal_error(ws_tx, None, None, Some(session_id), error);
            }
        }
        PanelMessage::TerminalList { request_id } => {
            let _ = send_node_message(
                ws_tx,
                &NodeMessage::TerminalListResult {
                    request_id,
                    sessions: terminals.list(),
                },
            );
        }
        PanelMessage::TerminalScrollback { session_id } => {
            match terminals.scrollback(session_id) {
                Ok(bytes) => {
                    let frame = encode_binary_frame(FRAME_SCROLLBACK, session_id, &bytes);
                    let _ = ws_tx.try_send(Message::Binary(frame.into()));
                }
                Err(error) => send_terminal_error(ws_tx, None, None, Some(session_id), error),
            }
        }
        PanelMessage::SystemSubscribe {
            request_id,
            interval_ms,
        } => {
            system_session.subscribe(ws_tx.clone(), request_id, interval_ms);
        }
        PanelMessage::SystemUnsubscribe { request_id } => {
            system_session.unsubscribe(ws_tx, request_id);
        }
        PanelMessage::ProcessList {
            request_id,
            sort,
            order,
            search,
            limit,
        } => {
            if !system_session.is_subscribed() {
                let _ = send_node_message(
                    ws_tx,
                    &NodeMessage::SystemError {
                        request_id,
                        pid: None,
                        code: "not_subscribed".to_string(),
                        message: "process list requires an active system subscription".to_string(),
                    },
                );
            } else {
                let system = system.clone();
                let tx = ws_tx.clone();
                tokio::task::spawn_blocking(move || {
                    let result = system.process_list(&sort, &order, search.as_deref(), limit);
                    let _ = send_node_message(
                        &tx,
                        &NodeMessage::ProcessListResult {
                            request_id,
                            processes: result.processes,
                            total: result.total,
                            returned: result.returned,
                            sampled_at_ms: result.sampled_at_ms,
                            sort: result.sort,
                            order: result.order,
                            search: result.search,
                        },
                    );
                });
            }
        }
        PanelMessage::ProcessKill {
            request_id,
            pid,
            force,
            confirm,
        } => {
            let system = system.clone();
            let tx = ws_tx.clone();
            tokio::task::spawn_blocking(move || {
                let msg = match system.kill(pid, force, confirm) {
                    Ok(result) => NodeMessage::ProcessKillResult {
                        request_id,
                        pid: result.pid,
                        mode: result.mode,
                        exited: result.exited,
                        verified: result.verified,
                        message: result.message,
                    },
                    Err((code, message)) => NodeMessage::SystemError {
                        request_id,
                        pid: Some(pid),
                        code,
                        message,
                    },
                };
                let _ = send_node_message(&tx, &msg);
            });
        }
        // File messages are handled before this match.
        _ => {}
    }
}

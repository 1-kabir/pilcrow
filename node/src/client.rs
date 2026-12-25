use crate::backoff::Backoff;
use crate::credentials::Credentials;
use crate::files::{self, FileConnection, FileOut};
use crate::protocol::{
    decode_binary_frame, encode_binary_frame, NodeMessage, PanelMessage, FRAME_INPUT,
    FRAME_OUTPUT, FRAME_SCROLLBACK,
};
use crate::registry;
use crate::terminal::{TerminalEvent, TerminalManager};
use crate::{hostname, now_ms, DEFAULT_SCROLLBACK_LINES, NODE_VERSION};
use anyhow::{anyhow, Context, Result};
use futures_util::{SinkExt, StreamExt};
use std::collections::HashMap;
use std::path::Path;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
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
    if let Err(err) = files::cleanup_zip_tmp(state_dir) {
        eprintln!("warning: zip temp cleanup failed: {err:#}");
    }
    // Terminal sessions live here, outside any panel connection, so they survive
    // panel disconnects and reconnects.
    let terminals = TerminalManager::with_state_dir(
        DEFAULT_SCROLLBACK_LINES,
        Some(state_dir.to_path_buf()),
    );
    let mut backoff = Backoff::new(BACKOFF_BASE_MS, BACKOFF_MAX_MS);
    let shutdown = tokio::signal::ctrl_c();
    tokio::pin!(shutdown);

    loop {
        let result = tokio::select! {
            _ = &mut shutdown => {
                eprintln!("node shutting down");
                break;
            }
            res = connect_and_serve(creds, &mut backoff, &terminals, state_dir) => res,
        };
        if let Err(err) = result {
            eprintln!("node connection ended: {err:#}");
        }
        let delay = backoff.next_delay();
        eprintln!("reconnecting in {}ms (attempt {})", delay.as_millis(), backoff.attempt());
        tokio::select! {
            _ = &mut shutdown => {
                eprintln!("node shutting down");
                break;
            }
            _ = tokio::time::sleep(delay) => {}
        }
    }

    terminals.close_all();
    if let Err(err) = registry::cleanup_strays(state_dir) {
        eprintln!("warning: stray process cleanup failed: {err:#}");
    }
    Ok(())
}

async fn connect_and_serve(
    creds: &Credentials,
    backoff: &mut Backoff,
    terminals: &TerminalManager,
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

    let (ws, _response) = connect_async(request)
        .await
        .with_context(|| format!("connecting to {}", creds.ws_url))?;
    backoff.reset();
    eprintln!("node connected to {}", creds.ws_url);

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
        },
    )?;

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
                Ok(other) => eprintln!("ignoring non-welcome greeting frame: {other:?}"),
                Err(err) => eprintln!("ignoring unexpected greeting frame: {err}"),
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
        Err(_) => eprintln!("warning: no welcome frame received, using default heartbeat interval"),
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
                                );
                            }
                            Err(err) => eprintln!("ignoring unrecognised panel message: {err}"),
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
                    Some(Ok(Message::Close(_))) | None => {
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
    match msg {
        PanelMessage::Welcome { machine_id, .. } => {
            eprintln!("panel welcomed machine {machine_id}");
        }
        PanelMessage::HelloAck | PanelMessage::HeartbeatAck { .. } => {}
        PanelMessage::Error { message } => eprintln!("panel reported error: {message}"),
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
        // File messages are handled before this match.
        _ => {}
    }
}

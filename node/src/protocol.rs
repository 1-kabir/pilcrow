use serde::{Deserialize, Serialize};

/// Node <-> panel WebSocket protocol version. Major must match exactly; a
/// mismatch fails loudly on both sides instead of degrading silently.
pub const NODE_PROTOCOL_VERSION: &str = "1.0";

pub fn protocol_major(version: &str) -> Option<&str> {
    let major = version.trim().split('.').next()?;
    if !major.is_empty() && major.chars().all(|c| c.is_ascii_digit()) {
        Some(major)
    } else {
        None
    }
}

pub fn protocol_compatible(peer_version: &str) -> bool {
    match (protocol_major(peer_version), protocol_major(NODE_PROTOCOL_VERSION)) {
        (Some(a), Some(b)) => a == b,
        _ => false,
    }
}

/// Binary WebSocket frame types for terminal data.
pub const FRAME_OUTPUT: u8 = 0x01;
pub const FRAME_INPUT: u8 = 0x02;
pub const FRAME_SCROLLBACK: u8 = 0x03;
pub const FRAME_HEADER_LEN: usize = 5;
/// File range chunk data frame: `[kind u8][transfer_id u32 BE][seq u32 BE]` + payload.
pub const FRAME_FILE_DATA: u8 = 0x10;
pub const FILE_FRAME_HEADER_LEN: usize = 9;
/// Browser screencast JPEG frame: `[kind u8][seq u32 BE][ts_ms u64 BE][width u16 BE][height u16 BE]` + JPEG.
pub const FRAME_BROWSER: u8 = 0x20;
pub const BROWSER_FRAME_HEADER_LEN: usize = 17;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrowserFrame {
    pub seq: u32,
    pub ts_ms: u64,
    pub width: u16,
    pub height: u16,
    pub data: Vec<u8>,
}

pub fn encode_browser_frame(frame: &BrowserFrame) -> Vec<u8> {
    let mut out = Vec::with_capacity(BROWSER_FRAME_HEADER_LEN + frame.data.len());
    out.push(FRAME_BROWSER);
    out.extend_from_slice(&frame.seq.to_be_bytes());
    out.extend_from_slice(&frame.ts_ms.to_be_bytes());
    out.extend_from_slice(&frame.width.to_be_bytes());
    out.extend_from_slice(&frame.height.to_be_bytes());
    out.extend_from_slice(&frame.data);
    out
}

pub fn decode_browser_frame(data: &[u8]) -> Option<BrowserFrame> {
    if data.len() < BROWSER_FRAME_HEADER_LEN || data[0] != FRAME_BROWSER {
        return None;
    }
    let seq = u32::from_be_bytes([data[1], data[2], data[3], data[4]]);
    let ts_ms = u64::from_be_bytes([
        data[5], data[6], data[7], data[8], data[9], data[10], data[11], data[12],
    ]);
    let width = u16::from_be_bytes([data[13], data[14]]);
    let height = u16::from_be_bytes([data[15], data[16]]);
    Some(BrowserFrame {
        seq,
        ts_ms,
        width,
        height,
        data: data[BROWSER_FRAME_HEADER_LEN..].to_vec(),
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileFrame {
    pub transfer_id: u32,
    pub seq: u32,
    pub payload: Vec<u8>,
}

pub fn encode_file_frame(transfer_id: u32, seq: u32, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(FILE_FRAME_HEADER_LEN + payload.len());
    out.push(FRAME_FILE_DATA);
    out.extend_from_slice(&transfer_id.to_be_bytes());
    out.extend_from_slice(&seq.to_be_bytes());
    out.extend_from_slice(payload);
    out
}

pub fn decode_file_frame(data: &[u8]) -> Option<FileFrame> {
    if data.len() < FILE_FRAME_HEADER_LEN || data[0] != FRAME_FILE_DATA {
        return None;
    }
    let transfer_id = u32::from_be_bytes([data[1], data[2], data[3], data[4]]);
    let seq = u32::from_be_bytes([data[5], data[6], data[7], data[8]]);
    Some(FileFrame {
        transfer_id,
        seq,
        payload: data[FILE_FRAME_HEADER_LEN..].to_vec(),
    })
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FileEntry {
    pub name: String,
    pub path: String,
    pub size: u64,
    pub mtime_ms: u64,
    /// "file", "dir", "symlink" or "other".
    pub kind: String,
    pub hidden: bool,
    pub is_symlink: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BinaryFrame {
    pub kind: u8,
    pub session_id: u32,
    pub payload: Vec<u8>,
}

pub fn encode_binary_frame(kind: u8, session_id: u32, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(FRAME_HEADER_LEN + payload.len());
    out.push(kind);
    out.extend_from_slice(&session_id.to_be_bytes());
    out.extend_from_slice(payload);
    out
}

pub fn decode_binary_frame(data: &[u8]) -> Option<BinaryFrame> {
    if data.len() < FRAME_HEADER_LEN {
        return None;
    }
    let kind = data[0];
    if !matches!(kind, FRAME_OUTPUT | FRAME_INPUT | FRAME_SCROLLBACK) {
        return None;
    }
    let session_id = u32::from_be_bytes([data[1], data[2], data[3], data[4]]);
    Some(BinaryFrame {
        kind,
        session_id,
        payload: data[FRAME_HEADER_LEN..].to_vec(),
    })
}

/// A session that existed before a node restart and could not survive it.
/// Reported to the panel so sessions never vanish silently.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LostSession {
    pub session_id: u32,
    pub name: String,
    pub shell: String,
    pub state: String,
    pub exit_code: Option<i32>,
    /// Why the session is no longer available (for example "node_restart").
    pub reason: String,
}

/// CPU usage for the machine: aggregate and per-core percentages (0..=100).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SystemCpu {
    pub aggregate_pct: f32,
    pub per_core_pct: Vec<f32>,
    pub cores: u32,
}

/// RAM and swap. Percentages are relative to `total_bytes` / `swap_total_bytes`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SystemMemory {
    pub total_bytes: u64,
    pub used_bytes: u64,
    pub available_bytes: u64,
    pub used_pct: f32,
    pub swap_total_bytes: u64,
    pub swap_used_bytes: u64,
    pub swap_used_pct: f32,
}

/// Usage for one mounted filesystem.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct DiskUsage {
    pub mount: String,
    pub name: String,
    pub total_bytes: u64,
    pub used_bytes: u64,
    pub available_bytes: u64,
    pub used_pct: f32,
    pub removable: bool,
}

/// Machine-wide network throughput and lifetime byte counters.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct NetworkThroughput {
    pub rx_bytes_per_sec: u64,
    pub tx_bytes_per_sec: u64,
    pub total_received_bytes: u64,
    pub total_transmitted_bytes: u64,
    /// Wall time between the two counter samples; rates are divided by this.
    pub sampled_secs: f32,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SystemOs {
    pub name: String,
    pub os_version: String,
    pub kernel_version: String,
    pub hostname: String,
}

/// One system metrics sample. `ts_ms` is the node sample time.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SystemMetrics {
    pub ts_ms: u64,
    pub cpu: SystemCpu,
    pub memory: SystemMemory,
    pub disks: Vec<DiskUsage>,
    pub network: NetworkThroughput,
    pub uptime_secs: u64,
    pub os: SystemOs,
    pub node_version: String,
}

/// One process row for the process list. `cpu_pct` is percent of one core.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ProcessInfo {
    pub pid: u32,
    pub name: String,
    pub user: String,
    pub cpu_pct: f32,
    pub memory_bytes: u64,
    pub parent_pid: Option<u32>,
}

/// One browser profile found in a Chromium-family user data directory.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BrowserProfileInfo {
    /// Profile directory name, for example `Default` or `Profile 1`.
    pub id: String,
    pub name: String,
    pub path: String,
    pub is_default: bool,
    pub is_last_used: bool,
    /// True when the profile root shows an active browser lock (running browser).
    pub locked: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lock_pid: Option<u32>,
    /// True for a labelled fallback profile, never for the user's real profile.
    pub is_fallback: bool,
}

/// One detected Chromium-family browser. Uninstalled browsers are listed with
/// `installed: false` and no path so callers can show what was checked.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BrowserInfo {
    pub id: String,
    pub name: String,
    /// `brave`, `chrome`, `edge` or `chromium`.
    pub family: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    pub installed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile_root: Option<String>,
    pub profiles: Vec<BrowserProfileInfo>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BrowserTab {
    pub tab_id: String,
    pub title: String,
    pub url: String,
    pub active: bool,
}

/// Effective screencast settings for a quality preset.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct BrowserQualitySettings {
    pub fps: u32,
    /// 0 means native/full width (no maxWidth sent to CDP).
    pub max_width: u32,
    /// 0 means native/full height (no maxHeight sent to CDP).
    pub max_height: u32,
    pub jpeg_quality: u8,
}

/// Loopback-only CDP endpoint info. The host is always a loopback literal.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BrowserCdpInfo {
    pub host: String,
    pub port: u16,
    pub loopback_only: bool,
}

/// Browser session state. `state`: `idle`, `running`, `attached` or `crashed`.
/// `profile_mode`: `none`, `real`, `fallback` or `existing`. `audio` is always
/// false: the screencast has no audio channel.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BrowserSessionInfo {
    pub state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub browser_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub browser_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile_path: Option<String>,
    pub profile_mode: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile_note: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requested_profile_id: Option<String>,
    pub profile_locked: bool,
    /// `headful`, `headless` or `none` when no browser is running.
    pub display: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_note: Option<String>,
    /// True when attached to a browser the node did not launch.
    pub attached: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cdp: Option<BrowserCdpInfo>,
    /// `smooth`, `balanced`, `sharp` or `auto`.
    pub quality_mode: String,
    /// Effective preset after Auto adaptation: `smooth`, `balanced` or `sharp`.
    pub quality_preset: String,
    pub quality: BrowserQualitySettings,
    pub audio: bool,
    pub tabs: Vec<BrowserTab>,
    #[serde(default)]
    pub active_tab_id: Option<String>,
    pub screencast: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub crashed_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub crashed_message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub crashed_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct BrowserTouchPoint {
    pub x: f64,
    pub y: f64,
    #[serde(default)]
    pub id: Option<u32>,
}

/// Logical browser input. Encoded to CDP `Input.*` commands by the node.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum BrowserInputEvent {
    Click {
        x: f64,
        y: f64,
        #[serde(default)]
        button: Option<String>,
        #[serde(default)]
        click_count: Option<u32>,
        #[serde(default)]
        modifiers: Vec<String>,
    },
    Move {
        x: f64,
        y: f64,
        #[serde(default)]
        modifiers: Vec<String>,
    },
    Scroll {
        x: f64,
        y: f64,
        #[serde(default)]
        delta_x: f64,
        #[serde(default)]
        delta_y: f64,
        #[serde(default)]
        modifiers: Vec<String>,
    },
    Touch {
        /// `start`, `move`, `end` or `cancel`.
        phase: String,
        points: Vec<BrowserTouchPoint>,
        #[serde(default)]
        modifiers: Vec<String>,
    },
    Type {
        text: String,
    },
    Key {
        key: String,
        #[serde(default)]
        modifiers: Vec<String>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TerminalInfo {
    pub session_id: u32,
    pub name: String,
    pub shell: String,
    /// "running" or "exited"
    pub state: String,
    pub exit_code: Option<i32>,
    pub cols: u16,
    pub rows: u16,
    pub created_at_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum NodeMessage {
    Hello {
        node_version: String,
        hostname: String,
        os: String,
        protocol_version: String,
    },
    Heartbeat {
        ts: u64,
    },
    /// Sent after connect/reconnect so the panel refreshes its terminal cache.
    TerminalSync {
        sessions: Vec<TerminalInfo>,
    },
    /// Sessions owned before a node restart that did not survive. Sent once after
    /// the first reconnect so lost sessions are reported honestly.
    TerminalLost {
        sessions: Vec<LostSession>,
    },
    TerminalRenamed {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        session_id: u32,
        name: String,
    },
    TerminalCreated {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        attach_id: Option<String>,
        session: TerminalInfo,
    },
    TerminalAttached {
        session_id: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        attach_id: Option<String>,
        state: String,
        exit_code: Option<i32>,
        cols: u16,
        rows: u16,
    },
    TerminalState {
        session_id: u32,
        state: String,
        exit_code: Option<i32>,
    },
    TerminalExited {
        session_id: u32,
        exit_code: Option<i32>,
    },
    TerminalClosed {
        session_id: u32,
    },
    TerminalListResult {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        sessions: Vec<TerminalInfo>,
    },
    TerminalError {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        attach_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_id: Option<u32>,
        error: String,
    },
    /// Ack for `system_subscribe`; `interval_ms` is the effective (clamped) rate.
    SystemSubscribed {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        interval_ms: u64,
    },
    SystemUnsubscribed {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
    },
    /// Pushed only while the panel has an active system subscription.
    SystemMetrics {
        metrics: SystemMetrics,
    },
    ProcessListResult {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        processes: Vec<ProcessInfo>,
        /// Count after search, before the top-200 cap.
        total: u32,
        returned: u32,
        sampled_at_ms: u64,
        sort: String,
        order: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        search: Option<String>,
    },
    ProcessKillResult {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        pid: u32,
        /// "graceful" or "force".
        mode: String,
        exited: bool,
        verified: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message: Option<String>,
    },
    SystemError {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pid: Option<u32>,
        code: String,
        message: String,
    },
    BrowserDetected {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        browsers: Vec<BrowserInfo>,
    },
    BrowserLaunched {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        session: BrowserSessionInfo,
    },
    BrowserAttached {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        session: BrowserSessionInfo,
    },
    BrowserRelaunched {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        session: BrowserSessionInfo,
    },
    BrowserStatusResult {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        session: BrowserSessionInfo,
    },
    BrowserClosed {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        closed: bool,
        verified: bool,
        /// `launched`, `attached` or `none`.
        mode: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pid: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message: Option<String>,
    },
    BrowserTabsResult {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        tabs: Vec<BrowserTab>,
        #[serde(default)]
        active_tab_id: Option<String>,
    },
    BrowserNavigated {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        tab_id: String,
        action: String,
        url: String,
        can_go_back: bool,
        can_go_forward: bool,
    },
    BrowserInputResult {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        ok: bool,
    },
    BrowserQualityResult {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        mode: String,
        preset: String,
        quality: BrowserQualitySettings,
        auto: bool,
    },
    BrowserScreencastResult {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        enabled: bool,
    },
    /// One JPEG screenshot of a tab from CDP `Page.captureScreenshot`.
    BrowserScreenshotResult {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        tab_id: String,
        format: String,
        data_b64: String,
    },
    /// Push: the browser exited or its CDP connection was lost unexpectedly.
    BrowserCrashed {
        reason: String,
        message: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        exit_code: Option<i32>,
    },
    /// Push: Auto quality changed the effective preset.
    BrowserQualityChanged {
        mode: String,
        preset: String,
        quality: BrowserQualitySettings,
        reason: String,
    },
    BrowserError {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        code: String,
        message: String,
    },
    FileListResult {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        path: String,
        entries: Vec<FileEntry>,
        offset: u32,
        limit: u32,
        total: u64,
        has_more: bool,
        truncated: bool,
    },
    FileStatResult {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        path: String,
        size: u64,
        mtime_ms: u64,
        kind: String,
        hidden: bool,
        is_symlink: bool,
    },
    FileReadResult {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        path: String,
        content: String,
        mtime_ms: u64,
        hash: String,
        size: u64,
    },
    FileSaveResult {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        path: String,
        mtime_ms: u64,
        hash: String,
        size: u64,
    },
    FileCreateResult {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        path: String,
        kind: String,
    },
    FileRenameResult {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        path: String,
        new_path: String,
    },
    FileMoveResult {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        src: String,
        dest: String,
    },
    FileCopyResult {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        src: String,
        dest: String,
        copied_files: u64,
        copied_dirs: u64,
    },
    FileDeletePreview {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        path: String,
        item_count: u64,
        symlink_count: u64,
        requires_confirm: bool,
    },
    FileDeleteResult {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        path: String,
        deleted_count: u64,
        symlinks_not_followed: u64,
    },
    FileRangeData {
        transfer_id: u32,
        offset: u64,
        bytes: u32,
        eof: bool,
    },
    FileZipReady {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        transfer_id: u32,
        path: String,
        size: u64,
        entry_count: u64,
    },
    FileUploadStarted {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        upload_id: String,
        path: String,
        total_size: u64,
        received_bytes: u64,
        resumed: bool,
        restarted: bool,
    },
    FileUploadProgress {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        upload_id: String,
        received_bytes: u64,
        total_size: u64,
        complete: bool,
    },
    FileUploadDone {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        upload_id: String,
        path: String,
        size: u64,
    },
    FileUploadAborted {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        upload_id: String,
        aborted: bool,
        existed: bool,
    },
    FileUploadStatusResult {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        upload_id: String,
        path: String,
        /// "incomplete", "complete" or "not_found".
        state: String,
        received_bytes: u64,
        total_size: u64,
    },
    FileError {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        transfer_id: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        path: Option<String>,
        code: String,
        message: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expected_offset: Option<u64>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PanelMessage {
    Welcome {
        machine_id: String,
        #[serde(default)]
        heartbeat_interval_ms: Option<u64>,
        #[serde(default)]
        protocol_version: Option<String>,
        #[serde(default)]
        panel_version: Option<String>,
    },
    HelloAck,
    HeartbeatAck {
        ts: u64,
    },
    Error {
        message: String,
    },
    TerminalCreate {
        #[serde(default)]
        request_id: Option<String>,
        #[serde(default)]
        name: Option<String>,
        #[serde(default)]
        shell: Option<String>,
        cols: u16,
        rows: u16,
    },
    TerminalAttach {
        session_id: u32,
        #[serde(default)]
        attach_id: Option<String>,
    },
    TerminalDetach {
        session_id: u32,
    },
    TerminalResize {
        session_id: u32,
        cols: u16,
        rows: u16,
    },
    TerminalClose {
        session_id: u32,
    },
    TerminalRename {
        #[serde(default)]
        request_id: Option<String>,
        session_id: u32,
        name: String,
    },
    TerminalKey {
        session_id: u32,
        key: String,
    },
    TerminalList {
        #[serde(default)]
        request_id: Option<String>,
    },
    TerminalScrollback {
        session_id: u32,
    },
    SystemSubscribe {
        #[serde(default)]
        request_id: Option<String>,
        #[serde(default)]
        interval_ms: Option<u64>,
    },
    SystemUnsubscribe {
        #[serde(default)]
        request_id: Option<String>,
    },
    ProcessList {
        #[serde(default)]
        request_id: Option<String>,
        #[serde(default)]
        sort: String,
        #[serde(default)]
        order: String,
        #[serde(default)]
        search: Option<String>,
        #[serde(default)]
        limit: Option<u32>,
    },
    ProcessKill {
        #[serde(default)]
        request_id: Option<String>,
        pid: u32,
        #[serde(default)]
        force: bool,
        #[serde(default)]
        confirm: bool,
    },
    BrowserDetect {
        #[serde(default)]
        request_id: Option<String>,
    },
    BrowserLaunch {
        #[serde(default)]
        request_id: Option<String>,
        browser_id: String,
        #[serde(default)]
        profile_id: Option<String>,
        #[serde(default)]
        allow_fallback: bool,
        #[serde(default)]
        headless: Option<bool>,
        #[serde(default)]
        window_width: Option<u32>,
        #[serde(default)]
        window_height: Option<u32>,
    },
    BrowserAttach {
        #[serde(default)]
        request_id: Option<String>,
        #[serde(default)]
        port: Option<u16>,
        #[serde(default)]
        ws_url: Option<String>,
        #[serde(default)]
        browser_id: Option<String>,
        #[serde(default)]
        profile_id: Option<String>,
    },
    BrowserRelaunch {
        #[serde(default)]
        request_id: Option<String>,
    },
    BrowserClose {
        #[serde(default)]
        request_id: Option<String>,
    },
    BrowserStatus {
        #[serde(default)]
        request_id: Option<String>,
    },
    BrowserTabs {
        #[serde(default)]
        request_id: Option<String>,
        action: String,
        #[serde(default)]
        tab_id: Option<String>,
        #[serde(default)]
        url: Option<String>,
    },
    BrowserNavigate {
        #[serde(default)]
        request_id: Option<String>,
        #[serde(default)]
        tab_id: Option<String>,
        action: String,
        #[serde(default)]
        url: Option<String>,
    },
    BrowserInput {
        #[serde(default)]
        request_id: Option<String>,
        #[serde(default)]
        tab_id: Option<String>,
        event: BrowserInputEvent,
    },
    BrowserQuality {
        #[serde(default)]
        request_id: Option<String>,
        mode: String,
        #[serde(default)]
        preset: Option<String>,
    },
    BrowserScreencast {
        #[serde(default)]
        request_id: Option<String>,
        enabled: bool,
    },
    BrowserScreenshot {
        #[serde(default)]
        request_id: Option<String>,
        #[serde(default)]
        tab_id: Option<String>,
    },
    FileList {
        #[serde(default)]
        request_id: Option<String>,
        path: String,
        #[serde(default)]
        offset: u32,
        #[serde(default)]
        limit: u32,
        #[serde(default)]
        sort: String,
        #[serde(default)]
        order: String,
        #[serde(default)]
        hidden: bool,
        #[serde(default)]
        search: Option<String>,
    },
    FileStat {
        #[serde(default)]
        request_id: Option<String>,
        path: String,
    },
    FileRead {
        #[serde(default)]
        request_id: Option<String>,
        path: String,
    },
    FileSave {
        #[serde(default)]
        request_id: Option<String>,
        path: String,
        content: String,
        #[serde(default)]
        expected_mtime_ms: Option<u64>,
        #[serde(default)]
        expected_hash: Option<String>,
        #[serde(default)]
        force: bool,
    },
    FileCreate {
        #[serde(default)]
        request_id: Option<String>,
        path: String,
        kind: String,
    },
    FileRename {
        #[serde(default)]
        request_id: Option<String>,
        path: String,
        new_name: String,
    },
    FileMove {
        #[serde(default)]
        request_id: Option<String>,
        src: String,
        dest: String,
    },
    FileCopy {
        #[serde(default)]
        request_id: Option<String>,
        src: String,
        dest: String,
        #[serde(default)]
        recursive: bool,
    },
    FileDelete {
        #[serde(default)]
        request_id: Option<String>,
        path: String,
        #[serde(default)]
        recursive: bool,
        #[serde(default)]
        confirm: bool,
        #[serde(default)]
        follow_symlinks: bool,
    },
    FileReadRange {
        transfer_id: u32,
        path: String,
        offset: u64,
        length: u64,
    },
    FileZipStart {
        #[serde(default)]
        request_id: Option<String>,
        transfer_id: u32,
        path: String,
    },
    FileZipRange {
        transfer_id: u32,
        chunk_id: u32,
        offset: u64,
        length: u64,
    },
    FileZipClose {
        transfer_id: u32,
    },
    FileUploadStart {
        #[serde(default)]
        request_id: Option<String>,
        upload_id: String,
        path: String,
        total_size: u64,
        #[serde(default)]
        overwrite: bool,
    },
    FileUploadChunk {
        #[serde(default)]
        request_id: Option<String>,
        upload_id: String,
        path: String,
        offset: u64,
        total_size: u64,
        data_b64: String,
        #[serde(default)]
        last: bool,
    },
    FileUploadAbort {
        #[serde(default)]
        request_id: Option<String>,
        upload_id: String,
        path: String,
    },
    FileUploadStatus {
        #[serde(default)]
        request_id: Option<String>,
        upload_id: String,
        path: String,
        total_size: u64,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn node_messages_serialise_with_type_tag() {
        let hello = NodeMessage::Hello {
            node_version: "0.1.0".into(),
            hostname: "kabir-box".into(),
            os: "linux".into(),
            protocol_version: NODE_PROTOCOL_VERSION.into(),
        };
        assert_eq!(
            serde_json::to_string(&hello).unwrap(),
            r#"{"type":"hello","node_version":"0.1.0","hostname":"kabir-box","os":"linux","protocol_version":"1.0"}"#
        );
        let heartbeat = NodeMessage::Heartbeat { ts: 12345 };
        assert_eq!(
            serde_json::to_string(&heartbeat).unwrap(),
            r#"{"type":"heartbeat","ts":12345}"#
        );
    }

    #[test]
    fn protocol_compatibility_requires_same_major() {
        assert!(protocol_compatible("1.0"));
        assert!(protocol_compatible("1.7"));
        assert!(!protocol_compatible("2.0"));
        assert!(!protocol_compatible("0.9"));
        assert!(!protocol_compatible(""));
        assert!(!protocol_compatible("none"));
        assert_eq!(protocol_major("1.2"), Some("1"));
    }

    #[test]
    fn panel_messages_deserialise() {
        let welcome: PanelMessage =
            serde_json::from_str(r#"{"type":"welcome","machine_id":"m_1","heartbeat_interval_ms":250}"#)
                .unwrap();
        assert_eq!(
            welcome,
            PanelMessage::Welcome {
                machine_id: "m_1".into(),
                heartbeat_interval_ms: Some(250),
                protocol_version: None,
                panel_version: None,
            }
        );

        let ack: PanelMessage =
            serde_json::from_str(r#"{"type":"heartbeat_ack","ts":99}"#).unwrap();
        assert_eq!(ack, PanelMessage::HeartbeatAck { ts: 99 });

        let hello_ack: PanelMessage = serde_json::from_str(r#"{"type":"hello_ack"}"#).unwrap();
        assert_eq!(hello_ack, PanelMessage::HelloAck);

        let err: PanelMessage =
            serde_json::from_str(r#"{"type":"error","message":"invalid_json"}"#).unwrap();
        assert_eq!(err, PanelMessage::Error { message: "invalid_json".into() });
    }

    #[test]
    fn terminal_control_messages_roundtrip() {
        let create: PanelMessage = serde_json::from_str(
            r#"{"type":"terminal_create","request_id":"r1","name":"work","shell":"powershell","cols":120,"rows":40}"#,
        )
        .unwrap();
        assert_eq!(
            create,
            PanelMessage::TerminalCreate {
                request_id: Some("r1".into()),
                name: Some("work".into()),
                shell: Some("powershell".into()),
                cols: 120,
                rows: 40
            }
        );

        let resize: PanelMessage =
            serde_json::from_str(r#"{"type":"terminal_resize","session_id":7,"cols":80,"rows":24}"#)
                .unwrap();
        assert_eq!(resize, PanelMessage::TerminalResize { session_id: 7, cols: 80, rows: 24 });

        let key: PanelMessage =
            serde_json::from_str(r#"{"type":"terminal_key","session_id":7,"key":"ctrl+c"}"#).unwrap();
        assert_eq!(key, PanelMessage::TerminalKey { session_id: 7, key: "ctrl+c".into() });

        let exited = NodeMessage::TerminalExited { session_id: 7, exit_code: Some(0) };
        assert_eq!(
            serde_json::to_string(&exited).unwrap(),
            r#"{"type":"terminal_exited","session_id":7,"exit_code":0}"#
        );

        let rename: PanelMessage = serde_json::from_str(
            r#"{"type":"terminal_rename","request_id":"r2","session_id":7,"name":"build"}"#,
        )
        .unwrap();
        assert_eq!(
            rename,
            PanelMessage::TerminalRename {
                request_id: Some("r2".into()),
                session_id: 7,
                name: "build".into(),
            }
        );
        let renamed = NodeMessage::TerminalRenamed {
            request_id: Some("r2".into()),
            session_id: 7,
            name: "build".into(),
        };
        let renamed_json = serde_json::to_string(&renamed).unwrap();
        assert_eq!(
            renamed_json,
            r#"{"type":"terminal_renamed","request_id":"r2","session_id":7,"name":"build"}"#
        );

        let lost = NodeMessage::TerminalLost {
            sessions: vec![LostSession {
                session_id: 7,
                name: "build".into(),
                shell: "login".into(),
                state: "running".into(),
                exit_code: None,
                reason: "node_restart".into(),
            }],
        };
        let lost_json = serde_json::to_string(&lost).unwrap();
        assert!(lost_json.contains(r#""type":"terminal_lost""#));
        assert_eq!(serde_json::from_str::<NodeMessage>(&lost_json).unwrap(), lost);
    }

    #[test]
    fn binary_frames_roundtrip_and_reject_bad_input() {
        let frame = encode_binary_frame(FRAME_OUTPUT, 42, b"hello\r\n");
        assert_eq!(frame[0], FRAME_OUTPUT);
        assert_eq!(&frame[1..5], &42u32.to_be_bytes());
        let decoded = decode_binary_frame(&frame).unwrap();
        assert_eq!(decoded.kind, FRAME_OUTPUT);
        assert_eq!(decoded.session_id, 42);
        assert_eq!(decoded.payload, b"hello\r\n");

        assert!(decode_binary_frame(&[1, 2, 3]).is_none());
        assert!(decode_binary_frame(&[99, 0, 0, 0, 1]).is_none());
        // Empty payload is valid.
        let empty = encode_binary_frame(FRAME_INPUT, 1, b"");
        assert_eq!(decode_binary_frame(&empty).unwrap().payload, b"");
    }

    #[test]
    fn file_messages_and_frames_roundtrip() {
        let list: PanelMessage = serde_json::from_str(
            r#"{"type":"file_list","request_id":"r1","path":"/home/k","offset":0,"limit":50,"sort":"name","order":"asc","hidden":false,"search":"txt"}"#,
        )
        .unwrap();
        assert_eq!(
            list,
            PanelMessage::FileList {
                request_id: Some("r1".into()),
                path: "/home/k".into(),
                offset: 0,
                limit: 50,
                sort: "name".into(),
                order: "asc".into(),
                hidden: false,
                search: Some("txt".into()),
            }
        );
        let delete: PanelMessage = serde_json::from_str(
            r#"{"type":"file_delete","request_id":"r2","path":"/tmp/x","recursive":true,"confirm":false}"#,
        )
        .unwrap();
        assert_eq!(
            delete,
            PanelMessage::FileDelete {
                request_id: Some("r2".into()),
                path: "/tmp/x".into(),
                recursive: true,
                confirm: false,
                follow_symlinks: false,
            }
        );
        let uploaded = NodeMessage::FileUploadStarted {
            request_id: None,
            upload_id: "u1".into(),
            path: "/tmp/x".into(),
            total_size: 10,
            received_bytes: 4,
            resumed: true,
            restarted: false,
        };
        let json = serde_json::to_string(&uploaded).unwrap();
        assert!(json.contains(r#""type":"file_upload_started""#));
        assert!(!json.contains("request_id"));
        assert!(serde_json::from_str::<NodeMessage>(&json).is_ok());

        let frame = encode_file_frame(9, 3, b"chunk");
        // (system protocol test is below)
        assert_eq!(frame[0], FRAME_FILE_DATA);
        assert_eq!(frame.len(), FILE_FRAME_HEADER_LEN + 5);
        let decoded = decode_file_frame(&frame).unwrap();
        assert_eq!((decoded.transfer_id, decoded.seq), (9, 3));
        assert_eq!(decoded.payload, b"chunk");
        assert!(decode_file_frame(&[1, 2, 3]).is_none());
        assert!(decode_file_frame(&encode_binary_frame(FRAME_OUTPUT, 1, b"x")).is_none());
        assert!(decode_binary_frame(&frame).is_none());
    }

    #[test]
    fn browser_messages_and_frames_roundtrip() {
        let launch: PanelMessage = serde_json::from_str(
            r#"{"type":"browser_launch","request_id":"b1","browser_id":"brave","profile_id":"Default","allow_fallback":true,"window_width":1280,"window_height":720}"#,
        )
        .unwrap();
        assert_eq!(
            launch,
            PanelMessage::BrowserLaunch {
                request_id: Some("b1".into()),
                browser_id: "brave".into(),
                profile_id: Some("Default".into()),
                allow_fallback: true,
                headless: None,
                window_width: Some(1280),
                window_height: Some(720),
            }
        );
        // Input defaults: event payload decodes by `kind`.
        let input: PanelMessage = serde_json::from_str(
            r#"{"type":"browser_input","request_id":"i1","event":{"kind":"click","x":10,"y":20,"button":"left"}}"#,
        )
        .unwrap();
        assert_eq!(
            input,
            PanelMessage::BrowserInput {
                request_id: Some("i1".into()),
                tab_id: None,
                event: BrowserInputEvent::Click {
                    x: 10.0,
                    y: 20.0,
                    button: Some("left".into()),
                    click_count: None,
                    modifiers: vec![],
                },
            }
        );
        let key: PanelMessage = serde_json::from_str(
            r#"{"type":"browser_input","event":{"kind":"key","key":"Enter","modifiers":["ctrl"]}}"#,
        )
        .unwrap();
        assert_eq!(
            key,
            PanelMessage::BrowserInput {
                request_id: None,
                tab_id: None,
                event: BrowserInputEvent::Key {
                    key: "Enter".into(),
                    modifiers: vec!["ctrl".into()],
                },
            }
        );

        let session = BrowserSessionInfo {
            state: "running".into(),
            browser_id: Some("brave".into()),
            browser_name: Some("Brave".into()),
            profile_id: Some("Default".into()),
            profile_name: Some("Personal".into()),
            profile_path: Some("/home/k/.config/BraveSoftware/Brave-Browser/Default".into()),
            profile_mode: "real".into(),
            profile_note: None,
            requested_profile_id: None,
            profile_locked: false,
            display: "headless".into(),
            display_note: Some("no display; headless".into()),
            attached: false,
            pid: Some(42),
            cdp: Some(BrowserCdpInfo {
                host: "127.0.0.1".into(),
                port: 9222,
                loopback_only: true,
            }),
            quality_mode: "auto".into(),
            quality_preset: "balanced".into(),
            quality: BrowserQualitySettings {
                fps: 20,
                max_width: 1920,
                max_height: 1080,
                jpeg_quality: 72,
            },
            audio: false,
            tabs: vec![BrowserTab {
                tab_id: "t1".into(),
                title: "Example".into(),
                url: "https://example.com".into(),
                active: true,
            }],
            active_tab_id: Some("t1".into()),
            screencast: true,
            crashed_reason: None,
            crashed_message: None,
            crashed_at_ms: None,
            exit_code: None,
        };
        let launched = NodeMessage::BrowserLaunched {
            request_id: Some("b1".into()),
            session,
        };
        let json = serde_json::to_string(&launched).unwrap();
        assert!(json.contains(r#""type":"browser_launched""#));
        assert_eq!(serde_json::from_str::<NodeMessage>(&json).unwrap(), launched);

        let crashed = NodeMessage::BrowserCrashed {
            reason: "browser_exited".into(),
            message: "browser process exited".into(),
            exit_code: Some(139),
        };
        let json = serde_json::to_string(&crashed).unwrap();
        assert!(json.contains(r#""type":"browser_crashed""#));
        assert_eq!(serde_json::from_str::<NodeMessage>(&json).unwrap(), crashed);

        // Screenshot request/reply for MCP browser_screenshot.
        let shot_req: PanelMessage =
            serde_json::from_str(r#"{"type":"browser_screenshot","request_id":"sc1","tab_id":"t1"}"#)
                .unwrap();
        assert_eq!(
            shot_req,
            PanelMessage::BrowserScreenshot {
                request_id: Some("sc1".into()),
                tab_id: Some("t1".into()),
            }
        );
        let shot = NodeMessage::BrowserScreenshotResult {
            request_id: Some("sc1".into()),
            tab_id: "t1".into(),
            format: "jpeg".into(),
            data_b64: "ZmFrZQ==".into(),
        };
        let json = serde_json::to_string(&shot).unwrap();
        assert!(json.contains(r#""type":"browser_screenshot_result""#));
        assert_eq!(serde_json::from_str::<NodeMessage>(&json).unwrap(), shot);

        let frame = BrowserFrame {
            seq: 7,
            ts_ms: 1_700_000_000_000,
            width: 1280,
            height: 720,
            data: vec![0xff, 0xd8, 0xff, 0xd9],
        };
        let bytes = encode_browser_frame(&frame);
        assert_eq!(bytes[0], FRAME_BROWSER);
        assert_eq!(bytes.len(), BROWSER_FRAME_HEADER_LEN + 4);
        assert_eq!(decode_browser_frame(&bytes).unwrap(), frame);
        assert!(decode_browser_frame(&[1, 2, 3]).is_none());
        let mut wrong = bytes.clone();
        wrong[0] = 0x01;
        assert!(decode_browser_frame(&wrong).is_none());
        // Terminal/file frame decoders reject browser frames.
        assert!(decode_binary_frame(&bytes).is_none());
        assert!(decode_file_frame(&bytes).is_none());
    }

    #[test]
    fn system_and_process_messages_roundtrip() {
        let sub: PanelMessage = serde_json::from_str(
            r#"{"type":"system_subscribe","request_id":"s1","interval_ms":2000}"#,
        )
        .unwrap();
        assert_eq!(
            sub,
            PanelMessage::SystemSubscribe {
                request_id: Some("s1".into()),
                interval_ms: Some(2000)
            }
        );
        let unsub: PanelMessage =
            serde_json::from_str(r#"{"type":"system_unsubscribe","request_id":"s2"}"#).unwrap();
        assert_eq!(
            unsub,
            PanelMessage::SystemUnsubscribe {
                request_id: Some("s2".into())
            }
        );
        let list: PanelMessage = serde_json::from_str(
            r#"{"type":"process_list","request_id":"p1","sort":"memory","order":"desc","search":"ssh","limit":25}"#,
        )
        .unwrap();
        assert_eq!(
            list,
            PanelMessage::ProcessList {
                request_id: Some("p1".into()),
                sort: "memory".into(),
                order: "desc".into(),
                search: Some("ssh".into()),
                limit: Some(25),
            }
        );
        let kill: PanelMessage = serde_json::from_str(
            r#"{"type":"process_kill","request_id":"k1","pid":42,"force":true,"confirm":true}"#,
        )
        .unwrap();
        assert_eq!(
            kill,
            PanelMessage::ProcessKill {
                request_id: Some("k1".into()),
                pid: 42,
                force: true,
                confirm: true,
            }
        );
        // confirm defaults to false so a kill message without it is rejected by the node.
        let kill_no_confirm: PanelMessage =
            serde_json::from_str(r#"{"type":"process_kill","pid":42}"#).unwrap();
        assert_eq!(
            kill_no_confirm,
            PanelMessage::ProcessKill {
                request_id: None,
                pid: 42,
                force: false,
                confirm: false,
            }
        );

        let metrics = SystemMetrics {
            ts_ms: 1700000000000,
            cpu: SystemCpu {
                aggregate_pct: 12.5,
                per_core_pct: vec![10.0, 15.0],
                cores: 2,
            },
            memory: SystemMemory {
                total_bytes: 8_000_000_000,
                used_bytes: 3_000_000_000,
                available_bytes: 5_000_000_000,
                used_pct: 37.5,
                swap_total_bytes: 1_000_000_000,
                swap_used_bytes: 0,
                swap_used_pct: 0.0,
            },
            disks: vec![DiskUsage {
                mount: "/".into(),
                name: "/dev/sda1".into(),
                total_bytes: 100_000_000_000,
                used_bytes: 40_000_000_000,
                available_bytes: 60_000_000_000,
                used_pct: 40.0,
                removable: false,
            }],
            network: NetworkThroughput {
                rx_bytes_per_sec: 1000,
                tx_bytes_per_sec: 500,
                total_received_bytes: 1_000_000,
                total_transmitted_bytes: 500_000,
                sampled_secs: 2.0,
            },
            uptime_secs: 12345,
            os: SystemOs {
                name: "Linux".into(),
                os_version: "6.1".into(),
                kernel_version: "6.1.0".into(),
                hostname: "box".into(),
            },
            node_version: "0.1.0".into(),
        };
        let push = NodeMessage::SystemMetrics {
            metrics: metrics.clone(),
        };
        let json = serde_json::to_string(&push).unwrap();
        assert!(json.contains(r#""type":"system_metrics""#));
        assert_eq!(serde_json::from_str::<NodeMessage>(&json).unwrap(), push);

        let result = NodeMessage::ProcessListResult {
            request_id: Some("p1".into()),
            processes: vec![ProcessInfo {
                pid: 42,
                name: "sshd".into(),
                user: "root".into(),
                cpu_pct: 0.5,
                memory_bytes: 1024,
                parent_pid: Some(1),
            }],
            total: 350,
            returned: 1,
            sampled_at_ms: 1700000000000,
            sort: "cpu".into(),
            order: "desc".into(),
            search: None,
        };
        let json = serde_json::to_string(&result).unwrap();
        assert!(!json.contains("search"));
        assert_eq!(serde_json::from_str::<NodeMessage>(&json).unwrap(), result);

        let kill_result = NodeMessage::ProcessKillResult {
            request_id: Some("k1".into()),
            pid: 42,
            mode: "graceful".into(),
            exited: false,
            verified: true,
            message: Some("still running".into()),
        };
        let json = serde_json::to_string(&kill_result).unwrap();
        assert_eq!(serde_json::from_str::<NodeMessage>(&json).unwrap(), kill_result);

        let err = NodeMessage::SystemError {
            request_id: Some("k1".into()),
            pid: Some(42),
            code: "permission_denied".into(),
            message: "permission denied".into(),
        };
        let json = serde_json::to_string(&err).unwrap();
        assert!(json.contains(r#""code":"permission_denied""#));
        assert_eq!(serde_json::from_str::<NodeMessage>(&json).unwrap(), err);
    }
}

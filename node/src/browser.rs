//! Node-side real Chromium-family browser control through the Chrome DevTools
//! Protocol (CDP) over a localhost WebSocket only.
//!
//! The browser is owned by the node, not by a panel connection: panel
//! disconnect stops the screencast relay but leaves the browser and its tabs
//! running. Only an explicit `browser_close` ends it (whole process tree).
//! Locked profiles are never switched silently: the node first tries to attach
//! through localhost CDP, otherwise it either refuses (`profile_locked`) or
//! starts a clearly labelled fallback profile when `allow_fallback` is set.

use crate::protocol::{
    encode_browser_frame, BrowserFrame, BrowserInfo, BrowserInputEvent, BrowserProfileInfo,
    BrowserQualitySettings, BrowserSessionInfo, BrowserTab, NodeMessage, PanelMessage,
};
use crate::registry;
use crate::now_ms;
use base64::Engine;
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};
use tokio::sync::{broadcast, mpsc, oneshot, Mutex, Notify};
use tokio::task::JoinHandle;
use tokio::time::timeout;
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::Message;

pub const DEFAULT_WINDOW_WIDTH: u32 = 1280;
pub const DEFAULT_WINDOW_HEIGHT: u32 = 800;
pub const CDP_CONNECT_TIMEOUT_MS: u64 = 5000;
pub const CDP_CALL_TIMEOUT_MS: u64 = 10_000;
pub const LAUNCH_TIMEOUT_MS: u64 = 15_000;
pub const MAX_CDP_COMMAND_QUEUE: usize = 256;
pub const MAX_CDP_EVENT_BACKLOG: usize = 64;
pub const AUTO_EVAL_INTERVAL_MS: u64 = 1000;
pub const DEFAULT_ATTACH_PORTS: &[u16] = &[9222, 9223, 9224];
pub const BROWSER_CLOSE_GRACE_MS: u64 = 1000;
pub const INPUT_QUEUE_CAPACITY: usize = 128;
pub const COMMAND_QUEUE_CAPACITY: usize = 128;

// ---- quality presets -------------------------------------------------------

/// Smooth: 30fps, lower resolution, lighter JPEG.
pub const PRESET_SMOOTH: BrowserQualitySettings = BrowserQualitySettings {
    fps: 30,
    max_width: 1280,
    max_height: 720,
    jpeg_quality: 55,
};
/// Balanced: 20fps, native-ish (1080p cap), medium JPEG.
pub const PRESET_BALANCED: BrowserQualitySettings = BrowserQualitySettings {
    fps: 20,
    max_width: 1920,
    max_height: 1080,
    jpeg_quality: 72,
};
/// Sharp: 10fps, full resolution, high JPEG quality.
pub const PRESET_SHARP: BrowserQualitySettings = BrowserQualitySettings {
    fps: 10,
    max_width: 0,
    max_height: 0,
    jpeg_quality: 90,
};

pub fn normalize_quality_mode(mode: &str) -> &'static str {
    match mode.trim().to_lowercase().as_str() {
        "smooth" => "smooth",
        "sharp" => "sharp",
        "auto" => "auto",
        _ => "balanced",
    }
}

pub fn normalize_preset(preset: &str) -> &'static str {
    match preset.trim().to_lowercase().as_str() {
        "smooth" => "smooth",
        "sharp" => "sharp",
        _ => "balanced",
    }
}

pub fn preset_settings(preset: &str) -> BrowserQualitySettings {
    match normalize_preset(preset) {
        "smooth" => PRESET_SMOOTH,
        "sharp" => PRESET_SHARP,
        _ => PRESET_BALANCED,
    }
}

/// CDP `Page.startScreencast` params for a preset. `maxWidth`/`maxHeight` are
/// omitted for full/native resolution (0).
pub fn screencast_params(settings: &BrowserQualitySettings) -> Value {
    let mut params = json!({
        "format": "jpeg",
        "quality": settings.jpeg_quality,
        "everyNthFrame": 1,
    });
    if settings.max_width > 0 {
        params["maxWidth"] = json!(settings.max_width);
    }
    if settings.max_height > 0 {
        params["maxHeight"] = json!(settings.max_height);
    }
    params
}

// ---- errors ---------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrowserError {
    pub code: String,
    pub message: String,
}

impl BrowserError {
    pub fn new(code: &str, message: impl Into<String>) -> Self {
        Self {
            code: code.to_string(),
            message: message.into(),
        }
    }
}

// ---- environment / detection ----------------------------------------------

/// Inputs for browser detection. Tests pass a temporary home and PATH so no
/// real browser or profile is touched.
#[derive(Debug, Clone)]
pub struct DetectEnv {
    pub home: PathBuf,
    pub path_dirs: Vec<PathBuf>,
    pub has_display: bool,
}

impl DetectEnv {
    pub fn from_env() -> Self {
        let home = std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        let path_dirs = std::env::var_os("PATH")
            .map(|p| std::env::split_paths(&p).collect())
            .unwrap_or_default();
        let has_display = display_exists();
        Self {
            home,
            path_dirs,
            has_display,
        }
    }

    pub fn for_tests(home: PathBuf, path_dirs: Vec<PathBuf>, has_display: bool) -> Self {
        Self {
            home,
            path_dirs,
            has_display,
        }
    }
}

#[cfg(unix)]
fn display_exists() -> bool {
    ["DISPLAY", "WAYLAND_DISPLAY"]
        .iter()
        .any(|k| std::env::var_os(k).map(|v| !v.is_empty()).unwrap_or(false))
}

#[cfg(not(unix))]
fn display_exists() -> bool {
    true
}

#[allow(dead_code)]
struct BrowserSpec {
    id: &'static str,
    name: &'static str,
    family: &'static str,
    linux_names: &'static [&'static str],
    linux_paths: &'static [&'static str],
    mac_paths: &'static [&'static str],
    win_rel: &'static str,
    linux_profile: &'static str,
    mac_profile: &'static str,
    win_profile: &'static str,
}

const BROWSER_SPECS: &[BrowserSpec] = &[
    BrowserSpec {
        id: "brave",
        name: "Brave",
        family: "brave",
        linux_names: &["brave-browser", "brave"],
        linux_paths: &[
            "/opt/brave.com/brave/brave-browser",
            "/snap/bin/brave",
        ],
        mac_paths: &["/Applications/Brave Browser.app/Contents/MacOS/Brave Browser"],
        win_rel: "BraveSoftware\\Brave-Browser\\Application\\brave.exe",
        linux_profile: ".config/BraveSoftware/Brave-Browser",
        mac_profile: "Library/Application Support/BraveSoftware/Brave-Browser",
        win_profile: "BraveSoftware\\Brave-Browser\\User Data",
    },
    BrowserSpec {
        id: "chrome",
        name: "Google Chrome",
        family: "chrome",
        linux_names: &["google-chrome", "google-chrome-stable"],
        linux_paths: &[
            "/opt/google/chrome/google-chrome",
            "/usr/bin/google-chrome",
            "/usr/bin/google-chrome-stable",
        ],
        mac_paths: &["/Applications/Google Chrome.app/Contents/MacOS/Google Chrome"],
        win_rel: "Google\\Chrome\\Application\\chrome.exe",
        linux_profile: ".config/google-chrome",
        mac_profile: "Library/Application Support/Google/Chrome",
        win_profile: "Google\\Chrome\\User Data",
    },
    BrowserSpec {
        id: "edge",
        name: "Microsoft Edge",
        family: "edge",
        linux_names: &["microsoft-edge", "microsoft-edge-stable"],
        linux_paths: &["/opt/microsoft/msedge/microsoft-edge"],
        mac_paths: &["/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge"],
        win_rel: "Microsoft\\Edge\\Application\\msedge.exe",
        linux_profile: ".config/microsoft-edge",
        mac_profile: "Library/Application Support/Microsoft Edge",
        win_profile: "Microsoft\\Edge\\User Data",
    },
    BrowserSpec {
        id: "chromium",
        name: "Chromium",
        family: "chromium",
        linux_names: &["chromium", "chromium-browser"],
        linux_paths: &["/usr/bin/chromium", "/usr/bin/chromium-browser", "/snap/bin/chromium"],
        mac_paths: &["/Applications/Chromium.app/Contents/MacOS/Chromium"],
        win_rel: "Chromium\\Application\\chrome.exe",
        linux_profile: ".config/chromium",
        mac_profile: "Library/Application Support/Chromium",
        win_profile: "Chromium\\User Data",
    },
];

fn is_executable(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn find_browser_path(spec: &BrowserSpec, env: &DetectEnv) -> Option<PathBuf> {
    #[cfg(target_os = "linux")]
    {
        for dir in &env.path_dirs {
            for name in spec.linux_names {
                let cand = dir.join(name);
                if is_executable(&cand) {
                    return Some(cand);
                }
            }
        }
        for abs in spec.linux_paths {
            let cand = PathBuf::from(abs);
            if is_executable(&cand) {
                return Some(cand);
            }
        }
        None
    }
    #[cfg(target_os = "macos")]
    {
        for abs in spec.mac_paths {
            let cand = PathBuf::from(abs);
            if is_executable(&cand) {
                return Some(cand);
            }
        }
        None
    }
    #[cfg(windows)]
    {
        let rel = spec.win_rel;
        for base in [
            std::env::var_os("LOCALAPPDATA").map(PathBuf::from),
            std::env::var_os("PROGRAMFILES").map(PathBuf::from),
            std::env::var_os("PROGRAMFILES(X86)").map(PathBuf::from),
        ]
        .into_iter()
        .flatten()
        {
            let cand = base.join(rel);
            if is_executable(&cand) {
                return Some(cand);
            }
        }
        None
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        let _ = (spec, env);
        None
    }
}

fn browser_profile_root(spec: &BrowserSpec, env: &DetectEnv) -> PathBuf {
    #[cfg(target_os = "macos")]
    {
        env.home.join(spec.mac_profile)
    }
    #[cfg(windows)]
    {
        let base = std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|| env.home.join("AppData").join("Local"));
        base.join(spec.win_profile)
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        env.home.join(spec.linux_profile)
    }
}

/// Parses the pid from a Chrome `SingletonLock` symlink target (`host-pid`).
pub fn parse_lock_pid(holder: &str) -> Option<u32> {
    holder.rsplit('-').next()?.parse::<u32>().ok()
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProfileLock {
    pub locked: bool,
    pub pid: Option<u32>,
    pub holder: Option<String>,
}

/// A Chromium profile root has `SingletonLock` (Linux/macOS) or `lockfile`
/// (Windows) while a browser instance holds it.
pub fn profile_lock(profile_root: &Path) -> ProfileLock {
    let singleton = profile_root.join("SingletonLock");
    if std::fs::symlink_metadata(&singleton).is_ok() {
        let holder = std::fs::read_link(&singleton)
            .ok()
            .map(|p| p.to_string_lossy().to_string());
        let pid = holder.as_deref().and_then(parse_lock_pid);
        return ProfileLock {
            locked: true,
            pid,
            holder: holder.or_else(|| Some("SingletonLock".to_string())),
        };
    }
    let lockfile = profile_root.join("lockfile");
    if lockfile.exists() {
        return ProfileLock {
            locked: true,
            pid: None,
            holder: Some("lockfile".to_string()),
        };
    }
    ProfileLock::default()
}

/// Labelled fallback profile root next to the real user data directory.
pub fn fallback_root(profile_root: &Path) -> PathBuf {
    let name = profile_root
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "browser".to_string());
    let parent = profile_root.parent().unwrap_or_else(|| Path::new("."));
    parent.join(format!("{name}-pilcrow-fallback"))
}

fn profile_has_marker(dir: &Path, name: &str) -> bool {
    name == "Default" || name.starts_with("Profile ") || dir.join("Preferences").is_file()
}

/// Reads profiles under a Chromium user data directory. Profile display names
/// come from `Preferences.profile.name`, then `Local State.profile.info_cache`,
/// then the directory name. A labelled fallback profile is appended when its
/// directory exists.
pub fn detect_profiles_in_root(profile_root: &Path) -> Vec<BrowserProfileInfo> {
    let mut profiles: Vec<BrowserProfileInfo> = Vec::new();
    let mut last_used: Option<String> = None;
    let mut info_cache_names: HashMap<String, String> = HashMap::new();
    if let Ok(raw) = std::fs::read_to_string(profile_root.join("Local State")) {
        if let Ok(v) = serde_json::from_str::<Value>(&raw) {
            last_used = v
                .pointer("/profile/last_used")
                .and_then(|s| s.as_str())
                .map(|s| s.to_string());
            if let Some(cache) = v.pointer("/profile/info_cache").and_then(|c| c.as_object()) {
                for (key, entry) in cache {
                    if let Some(name) = entry.get("name").and_then(|n| n.as_str()) {
                        info_cache_names.insert(key.clone(), name.to_string());
                    }
                }
            }
        }
    }
    let lock = profile_lock(profile_root);
    if let Ok(entries) = std::fs::read_dir(profile_root) {
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_dir() {
                continue;
            }
            let id = entry.file_name().to_string_lossy().to_string();
            if !profile_has_marker(&path, &id) {
                continue;
            }
            let name = std::fs::read_to_string(path.join("Preferences"))
                .ok()
                .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
                .and_then(|v| v.pointer("/profile/name").and_then(|n| n.as_str()).map(str::to_string))
                .or_else(|| info_cache_names.get(&id).cloned())
                .unwrap_or_else(|| id.clone());
            profiles.push(BrowserProfileInfo {
                id: id.clone(),
                name,
                path: path.to_string_lossy().to_string(),
                is_default: false,
                is_last_used: last_used.as_deref() == Some(id.as_str()),
                locked: lock.locked,
                lock_pid: lock.pid,
                is_fallback: false,
            });
        }
    }
    profiles.sort_by(|a, b| {
        b.is_last_used
            .cmp(&a.is_last_used)
            .then(a.id.cmp(&b.id))
    });
    if let Some(default_id) = last_used
        .as_ref()
        .filter(|id| profiles.iter().any(|p| &p.id == *id))
        .cloned()
        .or_else(|| {
            profiles
                .iter()
                .find(|p| p.id == "Default")
                .map(|p| p.id.clone())
        })
        .or_else(|| profiles.first().map(|p| p.id.clone()))
    {
        for p in &mut profiles {
            p.is_default = p.id == default_id;
        }
    }
    // Labelled fallback profile, never mixed with the real profiles.
    let fb_root = fallback_root(profile_root);
    let fb_dir = fb_root.join("Default");
    if fb_dir.is_dir() {
        let fb_lock = profile_lock(&fb_root);
        profiles.push(BrowserProfileInfo {
            id: "Default".to_string(),
            name: "Fallback profile (not your real profile)".to_string(),
            path: fb_dir.to_string_lossy().to_string(),
            is_default: false,
            is_last_used: false,
            locked: fb_lock.locked,
            lock_pid: fb_lock.pid,
            is_fallback: true,
        });
    }
    profiles
}

/// Detects all supported browsers (installed or not) and their profiles.
pub fn detect_browsers(env: &DetectEnv) -> Vec<BrowserInfo> {
    BROWSER_SPECS
        .iter()
        .map(|spec| {
            let path = find_browser_path(spec, env);
            let root = browser_profile_root(spec, env);
            let installed = path.is_some();
            let profiles = if installed {
                detect_profiles_in_root(&root)
            } else {
                Vec::new()
            };
            BrowserInfo {
                id: spec.id.to_string(),
                name: spec.name.to_string(),
                family: spec.family.to_string(),
                path: path.map(|p| p.to_string_lossy().to_string()),
                installed,
                profile_root: if root.is_dir() {
                    Some(root.to_string_lossy().to_string())
                } else {
                    None
                },
                profiles,
            }
        })
        .collect()
}

/// Chooses headful when a display exists, else headless, and labels the reason.
pub fn resolve_display(
    requested_headless: Option<bool>,
    has_display: bool,
) -> (String, Option<String>) {
    match (requested_headless, has_display) {
        (Some(true), _) => (
            "headless".to_string(),
            Some(if has_display {
                "headless requested".to_string()
            } else {
                "no display detected; headless".to_string()
            }),
        ),
        (Some(false), true) | (None, true) => (
            "headful".to_string(),
            Some("display detected; headful".to_string()),
        ),
        (Some(false), false) => (
            "headless".to_string(),
            Some("headful requested but no display detected; headless".to_string()),
        ),
        (None, false) => (
            "headless".to_string(),
            Some("no display detected; headless".to_string()),
        ),
    }
}

/// Launch arguments. CDP always binds to loopback only: `--remote-debugging-port=0`
/// plus `--remote-debugging-address=127.0.0.1`, and the node reads the chosen
/// port from `DevToolsActivePort` then validates it is a loopback URL.
pub fn launch_args(
    user_data_dir: &Path,
    display: &str,
    width: u32,
    height: u32,
) -> Vec<String> {
    let mut args = vec![
        format!("--user-data-dir={}", user_data_dir.display()),
        "--remote-debugging-port=0".to_string(),
        "--remote-debugging-address=127.0.0.1".to_string(),
        "--no-first-run".to_string(),
        "--no-default-browser-check".to_string(),
    ];
    if display == "headless" {
        args.push("--headless=new".to_string());
    } else {
        args.push("--new-window".to_string());
    }
    args.push(format!("--window-size={width},{height}"));
    args.push("about:blank".to_string());
    args
}

// ---- URL / CDP endpoint validation ----------------------------------------

/// Validates a CDP WebSocket URL is a loopback IP literal with an explicit
/// port. Rejects LAN/public hosts, `localhost` names and non-ws schemes.
pub fn validate_cdp_url(url: &str) -> Result<(String, u16), BrowserError> {
    let parsed = url::Url::parse(url)
        .map_err(|e| BrowserError::new("invalid_request", format!("invalid CDP URL: {e}")))?;
    if parsed.scheme() != "ws" {
        return Err(BrowserError::new(
            "cdp_not_local",
            "CDP URL must use ws:// on loopback",
        ));
    }
    let host = parsed
        .host_str()
        .ok_or_else(|| BrowserError::new("invalid_request", "CDP URL has no host"))?;
    let host_trimmed = host.trim_matches(['[', ']']);
    let is_loopback = host_trimmed
        .parse::<std::net::IpAddr>()
        .map(|ip| ip.is_loopback())
        .unwrap_or(false);
    if !is_loopback {
        return Err(BrowserError::new(
            "cdp_not_local",
            format!("CDP URL host {host} is not a loopback IP; CDP must stay on localhost"),
        ));
    }
    let port = parsed.port().ok_or_else(|| {
        BrowserError::new("invalid_request", "CDP URL must include an explicit port")
    })?;
    Ok((host_trimmed.to_string(), port))
}

pub fn cdp_ws_url_from_port(port: u16, path: &str) -> String {
    let path = if path.starts_with('/') {
        path.to_string()
    } else {
        format!("/{path}")
    };
    format!("ws://127.0.0.1:{port}{path}")
}

/// Parses the first two lines of Chrome's `DevToolsActivePort` file:
/// the port and the browser WebSocket path.
pub fn parse_devtools_active_port(content: &str) -> Result<(u16, String), BrowserError> {
    let mut lines = content.lines().map(str::trim).filter(|l| !l.is_empty());
    let port_line = lines
        .next()
        .ok_or_else(|| BrowserError::new("launch_failed", "empty DevToolsActivePort file"))?;
    let port = port_line
        .parse::<u16>()
        .map_err(|_| BrowserError::new("launch_failed", "invalid port in DevToolsActivePort"))?;
    let path = lines
        .next()
        .ok_or_else(|| BrowserError::new("launch_failed", "missing path in DevToolsActivePort"))?;
    if !path.starts_with('/') {
        return Err(BrowserError::new(
            "launch_failed",
            "invalid WebSocket path in DevToolsActivePort",
        ));
    }
    Ok((port, path.to_string()))
}

/// Turns address-bar text into an allowed URL. Only http, https and
/// `about:blank` are accepted; other schemes are rejected.
pub fn normalize_url(input: &str) -> Result<String, BrowserError> {
    let s = input.trim();
    if s.is_empty() {
        return Err(BrowserError::new("invalid_url", "url is required"));
    }
    if s == "about:blank" {
        return Ok(s.to_string());
    }
    if let Some((scheme, _)) = s.split_once("://") {
        let scheme = scheme.to_lowercase();
        if scheme != "http" && scheme != "https" {
            return Err(BrowserError::new(
                "invalid_url",
                format!("URL scheme '{scheme}' is not allowed; use http or https"),
            ));
        }
        let parsed = url::Url::parse(s)
            .map_err(|e| BrowserError::new("invalid_url", format!("invalid URL: {e}")))?;
        if parsed.host_str().is_none() {
            return Err(BrowserError::new("invalid_url", "URL has no host"));
        }
        return Ok(parsed.to_string());
    }
    if s.starts_with("about:") {
        return Err(BrowserError::new(
            "invalid_url",
            "only about:blank is allowed",
        ));
    }
    let prefixed = format!("https://{s}");
    let parsed = url::Url::parse(&prefixed)
        .map_err(|e| BrowserError::new("invalid_url", format!("invalid URL: {e}")))?;
    if parsed.host_str().is_none() {
        return Err(BrowserError::new("invalid_url", "URL has no host"));
    }
    Ok(parsed.to_string())
}

// ---- frame drop policy -----------------------------------------------------

/// Limits forwarded frames to the preset fps by dropping frames that arrive
/// sooner than the minimum interval. Dropped frames are counted, never buffered.
#[derive(Debug, Clone)]
pub struct FrameThrottle {
    min_interval_ms: u64,
    last_emit_ms: Option<u64>,
}

impl FrameThrottle {
    pub fn new(fps: u32) -> Self {
        let mut t = Self {
            min_interval_ms: 0,
            last_emit_ms: None,
        };
        t.set_fps(fps);
        t
    }

    pub fn set_fps(&mut self, fps: u32) {
        self.min_interval_ms = if fps == 0 {
            0
        } else {
            (1000 / fps as u64).max(1)
        };
    }

    pub fn min_interval_ms(&self) -> u64 {
        self.min_interval_ms
    }

    pub fn accept(&mut self, now_ms: u64) -> bool {
        if let Some(last) = self.last_emit_ms {
            if now_ms.saturating_sub(last) < self.min_interval_ms {
                return false;
            }
        }
        self.last_emit_ms = Some(now_ms);
        true
    }
}

struct SlotState<T> {
    value: Option<T>,
}

/// Single-slot latest-frame holder: a new frame replaces (drops) any frame that
/// was not consumed yet. Bounded by design: memory holds at most one frame.
pub struct LatestSlot<T> {
    state: StdMutex<SlotState<T>>,
    notify: Notify,
    offered: AtomicU64,
    dropped: AtomicU64,
}

impl<T> Default for LatestSlot<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T> LatestSlot<T> {
    pub fn new() -> Self {
        Self {
            state: StdMutex::new(SlotState { value: None }),
            notify: Notify::new(),
            offered: AtomicU64::new(0),
            dropped: AtomicU64::new(0),
        }
    }

    /// Stores `value`, replacing and dropping any older unconsumed value.
    /// Returns true when an older frame was replaced.
    pub fn offer(&self, value: T) -> bool {
        let replaced = {
            let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
            let replaced = guard.value.is_some();
            guard.value = Some(value);
            replaced
        };
        self.offered.fetch_add(1, Ordering::SeqCst);
        if replaced {
            self.dropped.fetch_add(1, Ordering::SeqCst);
        }
        self.notify.notify_one();
        replaced
    }

    pub fn take(&self) -> Option<T> {
        let mut guard = self.state.lock().unwrap_or_else(|p| p.into_inner());
        guard.value.take()
    }

    pub fn clear(&self) -> Option<T> {
        self.take()
    }

    pub fn note_dropped(&self) {
        self.dropped.fetch_add(1, Ordering::SeqCst);
    }

    pub fn offered(&self) -> u64 {
        self.offered.load(Ordering::SeqCst)
    }

    pub fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::SeqCst)
    }

    pub fn is_empty(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .value
            .is_none()
    }

    pub async fn notified(&self) {
        self.notify.notified().await;
    }
}

// ---- Auto quality ----------------------------------------------------------

pub const AUTO_HIGH_BYTES_PER_SEC: f64 = 2_500_000.0;
pub const AUTO_LOW_BYTES_PER_SEC: f64 = 800_000.0;
pub const AUTO_HIGH_LATENCY_MS: f32 = 250.0;
pub const AUTO_LOW_LATENCY_MS: f32 = 80.0;
pub const AUTO_LOW_FPS: f32 = 8.0;
pub const AUTO_GOOD_FPS: f32 = 18.0;
pub const AUTO_HIGH_DROP_RATIO: f32 = 0.5;
pub const AUTO_LOW_DROP_RATIO: f32 = 0.15;
pub const AUTO_GOOD_WINDOWS_REQUIRED: u8 = 3;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AutoSample {
    pub delivered_fps: f32,
    pub bytes_per_sec: f64,
    pub latency_ms: f32,
    pub drop_ratio: f32,
}

/// Auto mode state machine. Degrades one preset immediately when throughput,
/// latency or drop ratio is bad; recovers one preset after three healthy
/// one-second windows.
pub struct AutoQuality {
    preset: &'static str,
    good_windows: u8,
}

impl AutoQuality {
    pub fn new(start: &str) -> Self {
        Self {
            preset: normalize_preset(start),
            good_windows: 0,
        }
    }

    pub fn preset(&self) -> &'static str {
        self.preset
    }

    pub fn evaluate(&mut self, s: AutoSample) -> Option<(&'static str, &'static str)> {
        let unhealthy = s.bytes_per_sec > AUTO_HIGH_BYTES_PER_SEC
            || s.latency_ms > AUTO_HIGH_LATENCY_MS
            || s.delivered_fps < AUTO_LOW_FPS
            || s.drop_ratio > AUTO_HIGH_DROP_RATIO;
        let healthy = s.bytes_per_sec < AUTO_LOW_BYTES_PER_SEC
            && s.latency_ms < AUTO_LOW_LATENCY_MS
            && s.delivered_fps >= AUTO_GOOD_FPS
            && s.drop_ratio < AUTO_LOW_DROP_RATIO;
        if unhealthy {
            self.good_windows = 0;
            let next = match self.preset {
                "sharp" => Some(("balanced", "throughput_or_latency_high")),
                "balanced" => Some(("smooth", "throughput_or_latency_high")),
                _ => None,
            };
            if let Some((preset, reason)) = next {
                self.preset = preset;
                return Some((preset, reason));
            }
            return None;
        }
        if healthy {
            self.good_windows = self.good_windows.saturating_add(1);
            if self.good_windows >= AUTO_GOOD_WINDOWS_REQUIRED {
                self.good_windows = 0;
                let next = match self.preset {
                    "smooth" => Some(("balanced", "stable_low_latency")),
                    "balanced" => Some(("sharp", "stable_low_latency")),
                    _ => None,
                };
                if let Some((preset, reason)) = next {
                    self.preset = preset;
                    return Some((preset, reason));
                }
            }
        } else {
            self.good_windows = 0;
        }
        None
    }
}

// ---- input encoding --------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub struct CdpCommand {
    pub method: &'static str,
    pub params: Value,
}

pub fn modifiers_mask(mods: &[String]) -> u32 {
    let mut mask = 0u32;
    for m in mods {
        match m.trim().to_lowercase().as_str() {
            "alt" => mask |= 1,
            "ctrl" | "control" => mask |= 2,
            "meta" | "cmd" | "command" | "super" => mask |= 4,
            "shift" => mask |= 8,
            _ => {}
        }
    }
    mask
}

struct KeyDescriptor {
    key: String,
    code: String,
    vk: u32,
    text: Option<String>,
}

fn special_key(key: &str) -> Option<KeyDescriptor> {
    let (key, code, vk) = match key {
        "Enter" | "Return" => ("Enter", "Enter", 13u32),
        "Backspace" => ("Backspace", "Backspace", 8),
        "Tab" => ("Tab", "Tab", 9),
        "Escape" | "Esc" => ("Escape", "Escape", 27),
        "Delete" => ("Delete", "Delete", 46),
        "Insert" => ("Insert", "Insert", 45),
        "Home" => ("Home", "Home", 36),
        "End" => ("End", "End", 35),
        "PageUp" => ("PageUp", "PageUp", 33),
        "PageDown" => ("PageDown", "PageDown", 34),
        "ArrowLeft" | "Left" => ("ArrowLeft", "ArrowLeft", 37),
        "ArrowUp" | "Up" => ("ArrowUp", "ArrowUp", 38),
        "ArrowRight" | "Right" => ("ArrowRight", "ArrowRight", 39),
        "ArrowDown" | "Down" => ("ArrowDown", "ArrowDown", 40),
        " " | "Space" => (" ", "Space", 32),
        "Shift" => ("Shift", "ShiftLeft", 16),
        "Control" | "Ctrl" => ("Control", "ControlLeft", 17),
        "Alt" => ("Alt", "AltLeft", 18),
        "Meta" | "Cmd" | "Command" => ("Meta", "MetaLeft", 91),
        "F1" => ("F1", "F1", 112),
        "F2" => ("F2", "F2", 113),
        "F3" => ("F3", "F3", 114),
        "F4" => ("F4", "F4", 115),
        "F5" => ("F5", "F5", 116),
        "F6" => ("F6", "F6", 117),
        "F7" => ("F7", "F7", 118),
        "F8" => ("F8", "F8", 119),
        "F9" => ("F9", "F9", 120),
        "F10" => ("F10", "F10", 121),
        "F11" => ("F11", "F11", 122),
        "F12" => ("F12", "F12", 123),
        _ => return None,
    };
    Some(KeyDescriptor {
        key: key.to_string(),
        code: code.to_string(),
        vk,
        text: None,
    })
}

fn key_descriptor(key: &str, mask: u32) -> Result<KeyDescriptor, BrowserError> {
    if let Some(desc) = special_key(key) {
        return Ok(desc);
    }
    let mut chars = key.chars();
    let first = chars
        .next()
        .ok_or_else(|| BrowserError::new("invalid_input", "key must not be empty"))?;
    if chars.next().is_some() {
        return Err(BrowserError::new(
            "invalid_input",
            format!("unknown key: {key}"),
        ));
    }
    let shift = mask & 8 != 0;
    let mut ch = first;
    if shift && first.is_ascii_lowercase() {
        ch = first.to_ascii_uppercase();
    }
    let suppress_text = mask & (1 | 2 | 4) != 0;
    let text = if suppress_text {
        None
    } else {
        Some(ch.to_string())
    };
    let upper = ch.to_ascii_uppercase();
    let (code, vk) = if ch.is_ascii_alphabetic() {
        (format!("Key{upper}"), upper as u32)
    } else if ch.is_ascii_digit() {
        (format!("Digit{ch}"), ch as u32)
    } else {
        (ch.to_string(), 0)
    };
    Ok(KeyDescriptor {
        key: ch.to_string(),
        code,
        vk,
        text,
    })
}

fn finite_coord(x: f64, y: f64) -> Result<(), BrowserError> {
    if !x.is_finite() || !y.is_finite() || x < 0.0 || y < 0.0 {
        return Err(BrowserError::new(
            "invalid_input",
            "coordinates must be finite non-negative numbers",
        ));
    }
    Ok(())
}

/// Encodes a logical input event into CDP `Input.*` commands. Pure and fully
/// testable without a browser.
pub fn encode_input(event: &BrowserInputEvent) -> Result<Vec<CdpCommand>, BrowserError> {
    let mut out = Vec::new();
    match event {
        BrowserInputEvent::Click {
            x,
            y,
            button,
            click_count,
            modifiers,
        } => {
            finite_coord(*x, *y)?;
            let (btn, buttons) = match button.as_deref().unwrap_or("left") {
                "left" => ("left", 1i64),
                "right" => ("right", 2i64),
                "middle" => ("middle", 4i64),
                other => {
                    return Err(BrowserError::new(
                        "invalid_input",
                        format!("unknown mouse button: {other}"),
                    ))
                }
            };
            let mask = modifiers_mask(modifiers);
            let count = click_count.unwrap_or(1).clamp(1, 3);
            out.push(CdpCommand {
                method: "Input.dispatchMouseEvent",
                params: json!({
                    "type": "mousePressed",
                    "x": x,
                    "y": y,
                    "button": btn,
                    "buttons": buttons,
                    "clickCount": count,
                    "modifiers": mask,
                }),
            });
            out.push(CdpCommand {
                method: "Input.dispatchMouseEvent",
                params: json!({
                    "type": "mouseReleased",
                    "x": x,
                    "y": y,
                    "button": btn,
                    "buttons": 0,
                    "clickCount": count,
                    "modifiers": mask,
                }),
            });
        }
        BrowserInputEvent::Move { x, y, modifiers } => {
            finite_coord(*x, *y)?;
            out.push(CdpCommand {
                method: "Input.dispatchMouseEvent",
                params: json!({
                    "type": "mouseMoved",
                    "x": x,
                    "y": y,
                    "button": "none",
                    "modifiers": modifiers_mask(modifiers),
                }),
            });
        }
        BrowserInputEvent::Scroll {
            x,
            y,
            delta_x,
            delta_y,
            modifiers,
        } => {
            finite_coord(*x, *y)?;
            if !delta_x.is_finite() || !delta_y.is_finite() {
                return Err(BrowserError::new(
                    "invalid_input",
                    "scroll deltas must be finite",
                ));
            }
            out.push(CdpCommand {
                method: "Input.dispatchMouseEvent",
                params: json!({
                    "type": "mouseWheel",
                    "x": x,
                    "y": y,
                    "deltaX": delta_x,
                    "deltaY": delta_y,
                    "modifiers": modifiers_mask(modifiers),
                }),
            });
        }
        BrowserInputEvent::Touch {
            phase,
            points,
            modifiers,
        } => {
            let cdp_type = match phase.trim().to_lowercase().as_str() {
                "start" => "touchStart",
                "move" => "touchMove",
                "end" => "touchEnd",
                "cancel" => "touchCancel",
                other => {
                    return Err(BrowserError::new(
                        "invalid_input",
                        format!("unknown touch phase: {other}"),
                    ))
                }
            };
            if points.is_empty() {
                return Err(BrowserError::new(
                    "invalid_input",
                    "touch event needs at least one point",
                ));
            }
            let mut cdp_points = Vec::with_capacity(points.len());
            for (i, p) in points.iter().enumerate() {
                finite_coord(p.x, p.y)?;
                cdp_points.push(json!({
                    "x": p.x,
                    "y": p.y,
                    "id": p.id.unwrap_or(i as u32),
                }));
            }
            out.push(CdpCommand {
                method: "Input.dispatchTouchEvent",
                params: json!({
                    "type": cdp_type,
                    "touchPoints": cdp_points,
                    "modifiers": modifiers_mask(modifiers),
                }),
            });
        }
        BrowserInputEvent::Type { text } => {
            if !text.is_empty() {
                out.push(CdpCommand {
                    method: "Input.insertText",
                    params: json!({ "text": text }),
                });
            }
        }
        BrowserInputEvent::Key { key, modifiers } => {
            let mask = modifiers_mask(modifiers);
            let desc = key_descriptor(key, mask)?;
            let down_type = if desc.text.is_some() {
                "keyDown"
            } else {
                "rawKeyDown"
            };
            let mut down = json!({
                "type": down_type,
                "key": desc.key,
                "code": desc.code,
                "windowsVirtualKeyCode": desc.vk,
                "modifiers": mask,
            });
            if let Some(text) = &desc.text {
                down["text"] = json!(text);
                down["unmodifiedText"] = json!(text);
            }
            out.push(CdpCommand {
                method: "Input.dispatchKeyEvent",
                params: down,
            });
            out.push(CdpCommand {
                method: "Input.dispatchKeyEvent",
                params: json!({
                    "type": "keyUp",
                    "key": desc.key,
                    "code": desc.code,
                    "windowsVirtualKeyCode": desc.vk,
                    "modifiers": mask,
                }),
            });
        }
    }
    Ok(out)
}

// ---- CDP connection --------------------------------------------------------

#[derive(Debug, Clone)]
pub enum CdpEvent {
    ScreencastFrame {
        ack_session_id: u64,
        data_b64: String,
        width: u32,
        height: u32,
    },
    TargetDestroyed {
        tab_id: String,
    },
    TargetCrashed {
        tab_id: String,
        status: String,
        error_code: Option<i32>,
    },
    Disconnected {
        reason: String,
    },
}

struct CdpInner {
    next_id: AtomicU64,
    pending: StdMutex<HashMap<u64, oneshot::Sender<Result<Value, BrowserError>>>>,
    cmd_tx: mpsc::Sender<String>,
    ack_tx: mpsc::Sender<String>,
    events_tx: broadcast::Sender<CdpEvent>,
    closed: std::sync::atomic::AtomicBool,
}

/// One CDP WebSocket connection (localhost only). Commands are bounded; input
/// commands never share a queue with screencast frames (frames are dropped, not
/// queued).
pub struct CdpConn {
    inner: Arc<CdpInner>,
    tasks: StdMutex<Vec<JoinHandle<()>>>,
}

impl CdpConn {
    pub async fn connect(ws_url: &str) -> Result<Arc<CdpConn>, BrowserError> {
        validate_cdp_url(ws_url)?;
        let (ws, _) = timeout(
            Duration::from_millis(CDP_CONNECT_TIMEOUT_MS),
            connect_async(ws_url),
        )
        .await
        .map_err(|_| {
            BrowserError::new(
                "cdp_unreachable",
                format!("timed out connecting to CDP at {ws_url}"),
            )
        })?
        .map_err(|e| {
            BrowserError::new(
                "cdp_unreachable",
                format!("could not connect to local CDP: {e}"),
            )
        })?;
        let (mut write, mut read) = ws.split();
        let (cmd_tx, mut cmd_rx) = mpsc::channel::<String>(MAX_CDP_COMMAND_QUEUE);
        let (ack_tx, mut ack_rx) = mpsc::channel::<String>(MAX_CDP_EVENT_BACKLOG);
        let (events_tx, _) = broadcast::channel(MAX_CDP_EVENT_BACKLOG);
        let inner = Arc::new(CdpInner {
            next_id: AtomicU64::new(1),
            pending: StdMutex::new(HashMap::new()),
            cmd_tx,
            ack_tx,
            events_tx,
            closed: std::sync::atomic::AtomicBool::new(false),
        });
        let writer = tokio::spawn(async move {
            loop {
                let msg = tokio::select! {
                    biased;
                    Some(ack) = ack_rx.recv() => ack,
                    Some(cmd) = cmd_rx.recv() => cmd,
                    else => break,
                };
                if write.send(Message::Text(msg.into())).await.is_err() {
                    break;
                }
            }
        });
        let reader_inner = inner.clone();
        let reader = tokio::spawn(async move {
            let reason = loop {
                match read.next().await {
                    Some(Ok(Message::Text(text))) => {
                        handle_cdp_text(&reader_inner, text.as_str());
                    }
                    Some(Ok(Message::Ping(_))) => {
                        // tungstenite queues the pong; the writer flushes it with the next write.
                    }
                    Some(Ok(Message::Close(_))) => break "cdp_closed".to_string(),
                    Some(Ok(_)) => {}
                    Some(Err(e)) => break format!("cdp_error: {e}"),
                    None => break "cdp_closed".to_string(),
                }
            };
            reader_inner
                .closed
                .store(true, std::sync::atomic::Ordering::SeqCst);
            {
                let mut pending = reader_inner
                    .pending
                    .lock()
                    .unwrap_or_else(|p| p.into_inner());
                for (_, tx) in pending.drain() {
                    let _ = tx.send(Err(BrowserError::new(
                        "cdp_disconnected",
                        "CDP connection closed",
                    )));
                }
            }
            let _ = reader_inner
                .events_tx
                .send(CdpEvent::Disconnected { reason });
        });
        Ok(Arc::new(CdpConn {
            inner,
            tasks: StdMutex::new(vec![writer, reader]),
        }))
    }

    pub fn subscribe(&self) -> broadcast::Receiver<CdpEvent> {
        self.inner.events_tx.subscribe()
    }

    pub fn is_closed(&self) -> bool {
        self.inner
            .closed
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    pub async fn call(
        &self,
        method: &str,
        params: Value,
        session_id: Option<&str>,
    ) -> Result<Value, BrowserError> {
        if self.is_closed() {
            return Err(BrowserError::new(
                "cdp_disconnected",
                "CDP connection is closed",
            ));
        }
        let id = self
            .inner
            .next_id
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let mut msg = json!({ "id": id, "method": method, "params": params });
        if let Some(session) = session_id {
            msg["sessionId"] = json!(session);
        }
        let text = msg.to_string();
        let (tx, rx) = oneshot::channel();
        {
            let mut pending = self
                .inner
                .pending
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            pending.insert(id, tx);
        }
        let send_result = timeout(
            Duration::from_millis(CDP_CALL_TIMEOUT_MS),
            self.inner.cmd_tx.send(text),
        )
        .await;
        if !matches!(send_result, Ok(Ok(()))) {
            self.inner
                .pending
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .remove(&id);
            return Err(BrowserError::new(
                "cdp_disconnected",
                "CDP command queue closed or full",
            ));
        }
        match timeout(Duration::from_millis(CDP_CALL_TIMEOUT_MS), rx).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(BrowserError::new(
                "cdp_disconnected",
                "CDP connection closed before reply",
            )),
            Err(_) => {
                self.inner
                    .pending
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .remove(&id);
                Err(BrowserError::new(
                    "timeout",
                    format!("CDP method {method} timed out"),
                ))
            }
        }
    }

    pub fn shutdown(&self) {
        self.inner
            .closed
            .store(true, std::sync::atomic::Ordering::SeqCst);
        if let Ok(mut tasks) = self.tasks.lock() {
            for task in tasks.drain(..) {
                task.abort();
            }
        }
        let mut pending = self
            .inner
            .pending
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        for (_, tx) in pending.drain() {
            let _ = tx.send(Err(BrowserError::new(
                "cdp_disconnected",
                "CDP connection closed",
            )));
        }
    }
}

fn handle_cdp_text(inner: &CdpInner, text: &str) {
    let Ok(msg) = serde_json::from_str::<Value>(text) else {
        return;
    };
    if let Some(id) = msg.get("id").and_then(|v| v.as_u64()) {
        let tx = inner
            .pending
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&id);
        if let Some(tx) = tx {
            let result = if let Some(err) = msg.get("error") {
                let code = err.get("code").and_then(|c| c.as_i64()).unwrap_or(0);
                let message = err
                    .get("message")
                    .and_then(|m| m.as_str())
                    .unwrap_or("CDP error");
                Err(BrowserError::new(
                    "cdp_error",
                    format!("CDP error {code}: {message}"),
                ))
            } else {
                Ok(msg.get("result").cloned().unwrap_or(Value::Null))
            };
            let _ = tx.send(result);
        }
        return;
    }
    let Some(method) = msg.get("method").and_then(|m| m.as_str()) else {
        return;
    };
    let params = msg.get("params").cloned().unwrap_or(Value::Null);
    match method {
        "Page.screencastFrame" => {
            let ack_session_id = params
                .get("sessionId")
                .and_then(|v| v.as_u64())
                .unwrap_or(0);
            let data = params
                .get("data")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let width = params
                .pointer("/metadata/deviceWidth")
                .and_then(|v| v.as_f64())
                .unwrap_or(0.0)
                .max(0.0) as u32;
            let height = params
                .pointer("/metadata/deviceHeight")
                .and_then(|v| v.as_f64())
                .unwrap_or(0.0)
                .max(0.0) as u32;
            // Ack immediately (high-priority queue) so the browser keeps sending
            // frames even when the panel is slow.
            let ack_id = inner
                .next_id
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let ack = json!({
                "id": ack_id,
                "method": "Page.screencastFrameAck",
                "params": { "sessionId": ack_session_id },
            })
            .to_string();
            if inner.ack_tx.try_send(ack).is_ok() {
                let _ = inner.events_tx.send(CdpEvent::ScreencastFrame {
                    ack_session_id,
                    data_b64: data,
                    width,
                    height,
                });
            }
        }
        "Target.targetDestroyed" => {
            if let Some(tab_id) = params.get("targetId").and_then(|v| v.as_str()) {
                let _ = inner.events_tx.send(CdpEvent::TargetDestroyed {
                    tab_id: tab_id.to_string(),
                });
            }
        }
        "Target.targetCrashed" => {
            if let Some(tab_id) = params.get("targetId").and_then(|v| v.as_str()) {
                let _ = inner.events_tx.send(CdpEvent::TargetCrashed {
                    tab_id: tab_id.to_string(),
                    status: params
                        .get("status")
                        .and_then(|v| v.as_str())
                        .unwrap_or("crashed")
                        .to_string(),
                    error_code: params
                        .get("errorCode")
                        .and_then(|v| v.as_i64())
                        .map(|c| c as i32),
                });
            }
        }
        _ => {}
    }
}

async fn probe_cdp_port(port: u16) -> Result<String, BrowserError> {
    let url = format!("http://127.0.0.1:{port}/json/version");
    let client = reqwest::Client::builder()
        .timeout(Duration::from_millis(800))
        .no_proxy()
        .build()
        .map_err(|e| BrowserError::new("cdp_unreachable", format!("http client error: {e}")))?;
    let res = client.get(&url).send().await.map_err(|_| {
        BrowserError::new(
            "cdp_unreachable",
            format!("no local CDP endpoint on 127.0.0.1:{port}"),
        )
    })?;
    if !res.status().is_success() {
        return Err(BrowserError::new(
            "cdp_unreachable",
            format!("CDP endpoint on 127.0.0.1:{port} answered {}", res.status()),
        ));
    }
    let body: Value = res.json().await.map_err(|e| {
        BrowserError::new(
            "cdp_unreachable",
            format!("invalid /json/version reply: {e}"),
        )
    })?;
    let ws_url = body
        .get("webSocketDebuggerUrl")
        .and_then(|v| v.as_str())
        .ok_or_else(|| {
            BrowserError::new(
                "cdp_unreachable",
                "CDP /json/version has no webSocketDebuggerUrl",
            )
        })?;
    validate_cdp_url(ws_url)?;
    Ok(ws_url.to_string())
}

// ---- browser service -------------------------------------------------------

#[derive(Debug, Clone)]
pub struct LaunchRequest {
    pub browser_id: String,
    pub profile_id: Option<String>,
    pub allow_fallback: bool,
    pub headless: Option<bool>,
    pub window_width: Option<u32>,
    pub window_height: Option<u32>,
}

#[derive(Debug, Clone)]
pub struct AttachRequest {
    pub port: Option<u16>,
    pub ws_url: Option<String>,
    pub browser_id: Option<String>,
    pub profile_id: Option<String>,
}

#[derive(Debug, Clone)]
pub struct TabsOutcome {
    pub tabs: Vec<BrowserTab>,
    pub active_tab_id: Option<String>,
}

#[derive(Debug, Clone)]
pub struct ScreenshotOutcome {
    pub tab_id: String,
    pub format: String,
    pub data_b64: String,
}

#[derive(Debug, Clone)]
pub struct NavigateOutcome {
    pub tab_id: String,
    pub action: String,
    pub url: String,
    pub can_go_back: bool,
    pub can_go_forward: bool,
}

#[derive(Debug, Clone)]
pub struct CloseOutcome {
    pub closed: bool,
    pub verified: bool,
    pub mode: String,
    pub pid: Option<u32>,
    pub message: Option<String>,
}

#[derive(Debug, Clone)]
pub struct QualityOutcome {
    pub mode: String,
    pub preset: String,
    pub quality: BrowserQualitySettings,
    pub auto: bool,
}

#[derive(Debug, Clone)]
pub struct LaunchSpec {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub user_data_dir: PathBuf,
    pub browser_id: String,
}

pub type Launcher = Arc<
    dyn Fn(&LaunchSpec) -> Result<tokio::process::Child, BrowserError> + Send + Sync,
>;

fn spawn_browser(spec: &LaunchSpec) -> Result<tokio::process::Child, BrowserError> {
    let mut cmd = tokio::process::Command::new(&spec.program);
    cmd.args(&spec.args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(unix)]
    {
        cmd.process_group(0);
    }
    #[cfg(windows)]
    {
        cmd.creation_flags(0x00000200);
    }
    cmd.spawn().map_err(|e| {
        BrowserError::new(
            "launch_failed",
            format!("could not start {}: {e}", spec.program.display()),
        )
    })
}

#[derive(Debug, Clone)]
pub enum BrowserServiceEvent {
    Crashed {
        reason: String,
        message: String,
        exit_code: Option<i32>,
    },
    QualityChanged {
        mode: String,
        preset: String,
        quality: BrowserQualitySettings,
        reason: String,
    },
}

#[derive(Debug, Clone)]
struct LaunchConfig {
    browser_id: String,
    profile_id: Option<String>,
    allow_fallback: bool,
    headless: Option<bool>,
    window_width: u32,
    window_height: u32,
}

#[derive(Debug, Clone)]
struct AttachConfig {
    port: Option<u16>,
    ws_url: Option<String>,
    browser_id: Option<String>,
    profile_id: Option<String>,
}

#[derive(Debug, Clone)]
struct CrashedInfo {
    reason: String,
    message: String,
    exit_code: Option<i32>,
    at_ms: u64,
    browser_id: Option<String>,
    browser_name: Option<String>,
    profile_id: Option<String>,
    profile_name: Option<String>,
    profile_path: Option<String>,
    profile_mode: String,
    profile_note: Option<String>,
    requested_profile_id: Option<String>,
    profile_locked: bool,
    display: String,
    display_note: Option<String>,
    attached: bool,
    pid: Option<u32>,
    cdp_host: Option<String>,
    cdp_port: Option<u16>,
    tabs: Vec<BrowserTab>,
    active_tab_id: Option<String>,
}

#[derive(Default)]
struct FrameCounters {
    published: AtomicU64,
    dropped: AtomicU64,
    bytes: AtomicU64,
}

struct RunningBrowser {
    browser_id: String,
    browser_name: String,
    profile_id: String,
    profile_name: String,
    profile_path: String,
    profile_mode: &'static str,
    profile_note: Option<String>,
    requested_profile_id: Option<String>,
    profile_locked: bool,
    display: String,
    display_note: Option<String>,
    attached: bool,
    pid: Option<u32>,
    cdp: Arc<CdpConn>,
    cdp_host: String,
    cdp_port: u16,
    tabs: Vec<BrowserTab>,
    active_tab_id: Option<String>,
    sessions: HashMap<String, String>,
    screencast_enabled: bool,
    throttle: FrameThrottle,
    frame_seq: u32,
    counters: Arc<FrameCounters>,
    event_task: Option<JoinHandle<()>>,
    auto_task: Option<JoinHandle<()>>,
    watcher_task: Option<JoinHandle<()>>,
    closing: bool,
}

enum Phase {
    Idle,
    Running(Box<RunningBrowser>),
    Crashed(Box<CrashedInfo>),
}

struct BrowserState {
    phase: Phase,
    quality_mode: &'static str,
    quality_preset: &'static str,
    auto: AutoQuality,
    last_launch: Option<LaunchConfig>,
    last_attach: Option<AttachConfig>,
    last_profile_mode: &'static str,
}

struct Shared {
    state: Mutex<BrowserState>,
    events: broadcast::Sender<BrowserServiceEvent>,
    env: DetectEnv,
    state_dir: Option<PathBuf>,
    launcher: Option<Launcher>,
    probe_ports: Vec<u16>,
    frame_slot: Arc<LatestSlot<BrowserFrame>>,
}

impl Drop for Shared {
    fn drop(&mut self) {
        // Safety net for tests/panics: kill a launched browser tree we still own.
        if let Ok(st) = self.state.try_lock() {
            if let Phase::Running(r) = &st.phase {
                if !r.attached {
                    if let Some(pid) = r.pid {
                        registry::terminate_tree(pid, Some(pid as i32));
                    }
                }
            }
        }
    }
}

#[derive(Clone)]
pub struct BrowserService {
    shared: Arc<Shared>,
}

fn send_node_json(tx: &mpsc::Sender<Message>, msg: &NodeMessage) -> bool {
    let Ok(text) = serde_json::to_string(msg) else {
        return false;
    };
    tx.try_send(Message::Text(text.into())).is_ok()
}

fn kill_tree_blocking(pid: u32, state_dir: Option<PathBuf>) -> bool {
    let alive = registry::process_tree_alive(pid, Some(pid as i32));
    let ok = if alive {
        registry::terminate_tree(pid, Some(pid as i32))
    } else {
        true
    };
    if let Some(dir) = state_dir {
        let _ = registry::deregister_child(&dir, pid);
    }
    ok
}

async fn wait_for_cdp_endpoint(
    port_file: &Path,
    child: &mut tokio::process::Child,
) -> Result<(u16, String), BrowserError> {
    let deadline = Instant::now() + Duration::from_millis(LAUNCH_TIMEOUT_MS);
    loop {
        if let Ok(content) = std::fs::read_to_string(port_file) {
            if !content.trim().is_empty() {
                if let Ok(parsed) = parse_devtools_active_port(&content) {
                    return Ok(parsed);
                }
            }
        }
        if let Ok(Some(status)) = child.try_wait() {
            return Err(BrowserError::new(
                "launch_failed",
                format!(
                    "browser exited before CDP became ready (exit code {:?})",
                    status.code()
                ),
            ));
        }
        if Instant::now() >= deadline {
            return Err(BrowserError::new(
                "launch_failed",
                "browser did not open a localhost CDP endpoint in time (DevToolsActivePort missing)",
            ));
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn build_info(st: &BrowserState) -> BrowserSessionInfo {
    let quality = preset_settings(st.quality_preset);
    match &st.phase {
        Phase::Idle => BrowserSessionInfo {
            state: "idle".to_string(),
            browser_id: None,
            browser_name: None,
            profile_id: None,
            profile_name: None,
            profile_path: None,
            profile_mode: "none".to_string(),
            profile_note: None,
            requested_profile_id: None,
            profile_locked: false,
            display: "none".to_string(),
            display_note: None,
            attached: false,
            pid: None,
            cdp: None,
            quality_mode: st.quality_mode.to_string(),
            quality_preset: st.quality_preset.to_string(),
            quality,
            audio: false,
            tabs: Vec::new(),
            active_tab_id: None,
            screencast: false,
            crashed_reason: None,
            crashed_message: None,
            crashed_at_ms: None,
            exit_code: None,
        },
        Phase::Crashed(c) => BrowserSessionInfo {
            state: "crashed".to_string(),
            browser_id: c.browser_id.clone(),
            browser_name: c.browser_name.clone(),
            profile_id: c.profile_id.clone(),
            profile_name: c.profile_name.clone(),
            profile_path: c.profile_path.clone(),
            profile_mode: c.profile_mode.clone(),
            profile_note: c.profile_note.clone(),
            requested_profile_id: c.requested_profile_id.clone(),
            profile_locked: c.profile_locked,
            display: c.display.clone(),
            display_note: c.display_note.clone(),
            attached: c.attached,
            pid: c.pid,
            cdp: c.cdp_port.map(|port| crate::protocol::BrowserCdpInfo {
                host: c.cdp_host.clone().unwrap_or_else(|| "127.0.0.1".to_string()),
                port,
                loopback_only: true,
            }),
            quality_mode: st.quality_mode.to_string(),
            quality_preset: st.quality_preset.to_string(),
            quality,
            audio: false,
            tabs: c.tabs.iter().map(|t| BrowserTab { active: Some(&t.tab_id) == c.active_tab_id.as_ref(), ..t.clone() }).collect(),
            active_tab_id: c.active_tab_id.clone(),
            screencast: false,
            crashed_reason: Some(c.reason.clone()),
            crashed_message: Some(c.message.clone()),
            crashed_at_ms: Some(c.at_ms),
            exit_code: c.exit_code,
        },
        Phase::Running(r) => BrowserSessionInfo {
            state: if r.attached { "attached" } else { "running" }.to_string(),
            browser_id: Some(r.browser_id.clone()),
            browser_name: Some(r.browser_name.clone()),
            profile_id: Some(r.profile_id.clone()),
            profile_name: Some(r.profile_name.clone()),
            profile_path: Some(r.profile_path.clone()),
            profile_mode: r.profile_mode.to_string(),
            profile_note: r.profile_note.clone(),
            requested_profile_id: r.requested_profile_id.clone(),
            profile_locked: r.profile_locked,
            display: r.display.clone(),
            display_note: r.display_note.clone(),
            attached: r.attached,
            pid: r.pid,
            cdp: Some(crate::protocol::BrowserCdpInfo {
                host: r.cdp_host.clone(),
                port: r.cdp_port,
                loopback_only: true,
            }),
            quality_mode: st.quality_mode.to_string(),
            quality_preset: st.quality_preset.to_string(),
            quality,
            audio: false,
            tabs: r
                .tabs
                .iter()
                .map(|t| BrowserTab {
                    active: Some(&t.tab_id) == r.active_tab_id.as_ref(),
                    ..t.clone()
                })
                .collect(),
            active_tab_id: r.active_tab_id.clone(),
            screencast: r.screencast_enabled,
            crashed_reason: None,
            crashed_message: None,
            crashed_at_ms: None,
            exit_code: None,
        },
    }
}

struct RunningInit {
    browser_id: String,
    browser_name: String,
    profile_id: String,
    profile_name: String,
    profile_path: String,
    profile_mode: &'static str,
    profile_note: Option<String>,
    requested_profile_id: Option<String>,
    profile_locked: bool,
    display: String,
    display_note: Option<String>,
    attached: bool,
    pid: Option<u32>,
}

async fn list_targets(cdp: &Arc<CdpConn>) -> Result<Vec<BrowserTab>, BrowserError> {
    let value = cdp.call("Target.getTargets", json!({}), None).await?;
    let mut out = Vec::new();
    if let Some(infos) = value.get("targetInfos").and_then(|v| v.as_array()) {
        for info in infos {
            if info.get("type").and_then(|t| t.as_str()) != Some("page") {
                continue;
            }
            let Some(id) = info.get("targetId").and_then(|v| v.as_str()) else {
                continue;
            };
            out.push(BrowserTab {
                tab_id: id.to_string(),
                title: info
                    .get("title")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string(),
                url: info
                    .get("url")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string(),
                active: false,
            });
        }
    }
    Ok(out)
}

async fn ensure_session(
    r: &mut RunningBrowser,
    tab_id: &str,
) -> Result<String, BrowserError> {
    if let Some(session) = r.sessions.get(tab_id) {
        return Ok(session.clone());
    }
    let value = r
        .cdp
        .call(
            "Target.attachToTarget",
            json!({ "targetId": tab_id, "flatten": true }),
            None,
        )
        .await?;
    let session = value
        .get("sessionId")
        .and_then(|v| v.as_str())
        .ok_or_else(|| BrowserError::new("cdp_error", "Target.attachToTarget returned no sessionId"))?
        .to_string();
    r.sessions.insert(tab_id.to_string(), session.clone());
    Ok(session)
}

async fn refresh_tabs(r: &mut RunningBrowser) -> Result<Vec<BrowserTab>, BrowserError> {
    let mut tabs = list_targets(&r.cdp).await?;
    let live_ids: std::collections::HashSet<String> =
        tabs.iter().map(|t| t.tab_id.clone()).collect();
    r.sessions.retain(|k, _| live_ids.contains(k));
    let active_valid = r
        .active_tab_id
        .as_ref()
        .map(|id| live_ids.contains(id))
        .unwrap_or(false);
    if !active_valid {
        r.active_tab_id = tabs.first().map(|t| t.tab_id.clone());
    }
    for t in &mut tabs {
        t.active = Some(&t.tab_id) == r.active_tab_id.as_ref();
    }
    r.tabs = tabs.clone();
    Ok(tabs)
}

fn infer_browser(product: Option<&str>, requested: Option<&str>) -> (String, String) {
    if let Some(id) = requested {
        if let Some(spec) = BROWSER_SPECS.iter().find(|s| s.id == id) {
            return (spec.id.to_string(), spec.name.to_string());
        }
    }
    let p = product.unwrap_or("").to_lowercase();
    if p.contains("brave") {
        return ("brave".into(), "Brave".into());
    }
    if p.contains("edg") {
        return ("edge".into(), "Microsoft Edge".into());
    }
    if p.contains("chromium") {
        return ("chromium".into(), "Chromium".into());
    }
    if p.contains("chrome") {
        return ("chrome".into(), "Google Chrome".into());
    }
    ("chrome".into(), "Chromium-family browser".into())
}

// Keeps the event task free of self-abort: the event task itself passes
// `abort_event = false` and exits on its own.
fn crash_phase(
    st: &mut BrowserState,
    reason: &str,
    message: String,
    exit_code: Option<i32>,
    abort_event: bool,
) -> Option<(BrowserServiceEvent, Arc<CdpConn>)> {
    let should_crash = matches!(&st.phase, Phase::Running(r) if !r.closing);
    if !should_crash {
        return None;
    }
    let old = std::mem::replace(&mut st.phase, Phase::Idle);
    let Phase::Running(mut r) = old else {
        return None;
    };
    if let Some(h) = r.auto_task.take() {
        h.abort();
    }
    if abort_event {
        if let Some(h) = r.event_task.take() {
            h.abort();
        }
    }
    let cdp = r.cdp.clone();
    let info = CrashedInfo {
        reason: reason.to_string(),
        message: message.clone(),
        exit_code,
        at_ms: now_ms(),
        browser_id: Some(r.browser_id.clone()),
        browser_name: Some(r.browser_name.clone()),
        profile_id: Some(r.profile_id.clone()),
        profile_name: Some(r.profile_name.clone()),
        profile_path: Some(r.profile_path.clone()),
        profile_mode: r.profile_mode.to_string(),
        profile_note: r.profile_note.clone(),
        requested_profile_id: r.requested_profile_id.clone(),
        profile_locked: r.profile_locked,
        display: r.display.clone(),
        display_note: r.display_note.clone(),
        attached: r.attached,
        pid: r.pid,
        cdp_host: Some(r.cdp_host.clone()),
        cdp_port: Some(r.cdp_port),
        tabs: r.tabs.clone(),
        active_tab_id: r.active_tab_id.clone(),
    };
    st.last_profile_mode = r.profile_mode;
    st.phase = Phase::Crashed(Box::new(info));
    Some((
        BrowserServiceEvent::Crashed {
            reason: reason.to_string(),
            message,
            exit_code,
        },
        cdp,
    ))
}

fn spawn_browser_event_task(shared: Arc<Shared>, cdp: Arc<CdpConn>) -> JoinHandle<()> {
    let mut rx = cdp.subscribe();
    tokio::spawn(async move {
        loop {
            let event = match rx.recv().await {
                Ok(e) => e,
                Err(broadcast::error::RecvError::Lagged(n)) => {
                    let mut st = shared.state.lock().await;
                    if let Phase::Running(r) = &mut st.phase {
                        r.counters.dropped.fetch_add(n, Ordering::SeqCst);
                    }
                    continue;
                }
                Err(broadcast::error::RecvError::Closed) => break,
            };
            match event {
                CdpEvent::ScreencastFrame {
                    data_b64,
                    width,
                    height,
                    ..
                } => {
                    let mut st = shared.state.lock().await;
                    let Phase::Running(r) = &mut st.phase else {
                        continue;
                    };
                    if !r.screencast_enabled {
                        continue;
                    }
                    let now = now_ms();
                    if !r.throttle.accept(now) {
                        r.counters.dropped.fetch_add(1, Ordering::SeqCst);
                        continue;
                    }
                    let Ok(bytes) = base64::engine::general_purpose::STANDARD
                        .decode(data_b64.as_bytes())
                    else {
                        r.counters.dropped.fetch_add(1, Ordering::SeqCst);
                        continue;
                    };
                    r.frame_seq = r.frame_seq.wrapping_add(1);
                    let frame = BrowserFrame {
                        seq: r.frame_seq,
                        ts_ms: now,
                        width: width.min(u16::MAX as u32) as u16,
                        height: height.min(u16::MAX as u32) as u16,
                        data: bytes,
                    };
                    r.counters.published.fetch_add(1, Ordering::SeqCst);
                    r.counters
                        .bytes
                        .fetch_add(frame.data.len() as u64, Ordering::SeqCst);
                    shared.frame_slot.offer(frame);
                }
                CdpEvent::TargetDestroyed { tab_id } => {
                    let mut st = shared.state.lock().await;
                    let Phase::Running(r) = &mut st.phase else {
                        continue;
                    };
                    r.tabs.retain(|t| t.tab_id != tab_id);
                    r.sessions.remove(&tab_id);
                    if r.active_tab_id.as_deref() == Some(tab_id.as_str()) {
                        r.active_tab_id = r.tabs.first().map(|t| t.tab_id.clone());
                    }
                    let active = r.active_tab_id.clone();
                    for t in &mut r.tabs {
                        t.active = Some(&t.tab_id) == active.as_ref();
                    }
                }
                CdpEvent::TargetCrashed {
                    tab_id,
                    status,
                    error_code,
                } => {
                    let mut st = shared.state.lock().await;
                    let crashed = crash_phase(
                        &mut st,
                        "target_crashed",
                        format!(
                            "browser tab {tab_id} crashed (status {status}{})",
                            error_code
                                .map(|c| format!(", error code {c}"))
                                .unwrap_or_default()
                        ),
                        None,
                        false,
                    );
                    drop(st);
                    if let Some((ev, cdp)) = crashed {
                        cdp.shutdown();
                        let _ = shared.events.send(ev);
                    }
                    break;
                }
                CdpEvent::Disconnected { reason } => {
                    let mut st = shared.state.lock().await;
                    let crashed = crash_phase(
                        &mut st,
                        "cdp_disconnected",
                        format!("CDP connection to the browser was lost ({reason})"),
                        None,
                        false,
                    );
                    drop(st);
                    if let Some((ev, cdp)) = crashed {
                        cdp.shutdown();
                        let _ = shared.events.send(ev);
                    }
                    break;
                }
            }
        }
    })
}

fn spawn_process_watcher(
    shared: Arc<Shared>,
    pid: u32,
    mut child: tokio::process::Child,
    state_dir: Option<PathBuf>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let status = child.wait().await;
        let exit_code = status.ok().and_then(|s| s.code());
        if let Some(dir) = state_dir {
            let _ = registry::deregister_child(&dir, pid);
        }
        let mut st = shared.state.lock().await;
        let matches_pid = matches!(&st.phase, Phase::Running(r) if r.pid == Some(pid));
        let crashed = if matches_pid {
            let suffix = exit_code
                .map(|c| format!(" (exit code {c})"))
                .unwrap_or_default();
            crash_phase(
                &mut st,
                "browser_exited",
                format!("browser process exited unexpectedly{suffix}"),
                exit_code,
                true,
            )
        } else {
            None
        };
        drop(st);
        if let Some((ev, cdp)) = crashed {
            cdp.shutdown();
            let _ = shared.events.send(ev);
        }
    })
}

#[allow(clippy::too_many_arguments)]
async fn install_running(
    shared: &Arc<Shared>,
    st: &mut BrowserState,
    cdp: Arc<CdpConn>,
    host: String,
    port: u16,
    init: RunningInit,
    child: Option<tokio::process::Child>,
) -> Result<(), BrowserError> {
    let tabs = list_targets(&cdp).await?;
    let active_tab_id = tabs.first().map(|t| t.tab_id.clone());
    let _ = cdp
        .call("Target.setDiscoverTargets", json!({ "discover": true }), None)
        .await;
    let effective_preset = if st.quality_mode == "auto" {
        st.quality_preset
    } else {
        st.quality_mode
    };
    let settings = preset_settings(effective_preset);
    let event_task = spawn_browser_event_task(shared.clone(), cdp.clone());
    let watcher_task = match (child, init.pid) {
        (Some(child), Some(pid)) => Some(spawn_process_watcher(
            shared.clone(),
            pid,
            child,
            shared.state_dir.clone(),
        )),
        _ => None,
    };
    let running = RunningBrowser {
        browser_id: init.browser_id,
        browser_name: init.browser_name,
        profile_id: init.profile_id,
        profile_name: init.profile_name,
        profile_path: init.profile_path,
        profile_mode: init.profile_mode,
        profile_note: init.profile_note,
        requested_profile_id: init.requested_profile_id,
        profile_locked: init.profile_locked,
        display: init.display,
        display_note: init.display_note,
        attached: init.attached,
        pid: init.pid,
        cdp,
        cdp_host: host,
        cdp_port: port,
        tabs,
        active_tab_id,
        sessions: HashMap::new(),
        screencast_enabled: false,
        throttle: FrameThrottle::new(settings.fps),
        frame_seq: 0,
        counters: Arc::new(FrameCounters::default()),
        event_task: Some(event_task),
        auto_task: None,
        watcher_task,
        closing: false,
    };
    st.phase = Phase::Running(Box::new(running));
    Ok(())
}

impl BrowserService {
    pub fn new(state_dir: Option<PathBuf>) -> Self {
        Self::with_parts(
            DetectEnv::from_env(),
            state_dir,
            None,
            DEFAULT_ATTACH_PORTS.to_vec(),
        )
    }

    pub fn for_tests(
        env: DetectEnv,
        launcher: Option<Launcher>,
        probe_ports: Vec<u16>,
    ) -> Self {
        Self::with_parts(env, None, launcher, probe_ports)
    }

    fn with_parts(
        env: DetectEnv,
        state_dir: Option<PathBuf>,
        launcher: Option<Launcher>,
        probe_ports: Vec<u16>,
    ) -> Self {
        let (events, _) = broadcast::channel(64);
        Self {
            shared: Arc::new(Shared {
                state: Mutex::new(BrowserState {
                    phase: Phase::Idle,
                    quality_mode: "balanced",
                    quality_preset: "balanced",
                    auto: AutoQuality::new("balanced"),
                    last_launch: None,
                    last_attach: None,
                    last_profile_mode: "none",
                }),
                events,
                env,
                state_dir,
                launcher,
                probe_ports,
                frame_slot: Arc::new(LatestSlot::new()),
            }),
        }
    }

    pub fn subscribe_events(&self) -> broadcast::Receiver<BrowserServiceEvent> {
        self.shared.events.subscribe()
    }

    pub fn frame_slot(&self) -> Arc<LatestSlot<BrowserFrame>> {
        self.shared.frame_slot.clone()
    }

    pub async fn detect(&self) -> Vec<BrowserInfo> {
        let env = self.shared.env.clone();
        tokio::task::spawn_blocking(move || detect_browsers(&env))
            .await
            .unwrap_or_default()
    }

    pub async fn status(&self) -> BrowserSessionInfo {
        let st = self.shared.state.lock().await;
        build_info(&st)
    }

    pub async fn launch(&self, req: LaunchRequest) -> Result<BrowserSessionInfo, BrowserError> {
        self.launch_inner(req, false).await
    }

    async fn launch_inner(
        &self,
        req: LaunchRequest,
        force_fallback: bool,
    ) -> Result<BrowserSessionInfo, BrowserError> {
        let width = req
            .window_width
            .unwrap_or(DEFAULT_WINDOW_WIDTH)
            .clamp(320, 7680);
        let height = req
            .window_height
            .unwrap_or(DEFAULT_WINDOW_HEIGHT)
            .clamp(240, 4320);
        let cfg = LaunchConfig {
            browser_id: req.browser_id.trim().to_string(),
            profile_id: req.profile_id.clone(),
            allow_fallback: req.allow_fallback,
            headless: req.headless,
            window_width: width,
            window_height: height,
        };
        if cfg.browser_id.is_empty() {
            return Err(BrowserError::new("invalid_request", "browser_id is required"));
        }
        let mut st = self.shared.state.lock().await;
        if let Phase::Running(r) = &st.phase {
            let same_browser = r.browser_id == cfg.browser_id;
            let same_profile = match &cfg.profile_id {
                None => true,
                Some(id) => {
                    &r.profile_id == id || r.requested_profile_id.as_ref() == Some(id)
                }
            };
            if same_browser && same_profile {
                return Ok(build_info(&st));
            }
            return Err(BrowserError::new(
                "already_running",
                format!(
                    "a browser is already running ({}); close it before launching another",
                    r.browser_name
                ),
            ));
        }
        let env = self.shared.env.clone();
        let browsers = tokio::task::spawn_blocking(move || detect_browsers(&env))
            .await
            .unwrap_or_default();
        let browser = browsers
            .into_iter()
            .find(|b| b.id == cfg.browser_id)
            .ok_or_else(|| {
                BrowserError::new(
                    "browser_not_found",
                    format!("unknown browser id: {}", cfg.browser_id),
                )
            })?;
        if !browser.installed {
            return Err(BrowserError::new(
                "browser_not_installed",
                format!("{} is not installed on this machine", browser.name),
            ));
        }
        let browser_path = PathBuf::from(browser.path.clone().ok_or_else(|| {
            BrowserError::new(
                "browser_not_installed",
                format!("{} executable not found", browser.name),
            )
        })?);
        let profile_root = PathBuf::from(browser.profile_root.clone().ok_or_else(|| {
            BrowserError::new(
                "profile_not_found",
                format!("no profile directory found for {}", browser.name),
            )
        })?);
        let real_profiles: Vec<BrowserProfileInfo> = browser
            .profiles
            .iter()
            .filter(|p| !p.is_fallback)
            .cloned()
            .collect();
        let selected = match &cfg.profile_id {
            Some(id) => real_profiles
                .iter()
                .find(|p| &p.id == id)
                .cloned()
                .ok_or_else(|| {
                    BrowserError::new(
                        "profile_not_found",
                        format!("profile '{id}' was not found for {}", browser.name),
                    )
                })?,
            None => real_profiles
                .iter()
                .find(|p| p.is_default)
                .or_else(|| real_profiles.first())
                .cloned()
                .ok_or_else(|| {
                    BrowserError::new(
                        "profile_not_found",
                        format!("no profiles found under {}", profile_root.display()),
                    )
                })?,
        };
        let (display, display_note) = resolve_display(cfg.headless, self.shared.env.has_display);
        let mut use_fallback = force_fallback;
        let mut profile_mode: &'static str = "real";
        let mut profile_note: Option<String> = None;
        let mut requested_profile_id = cfg.profile_id.clone();
        if !use_fallback && selected.locked {
            // Locked profile: try localhost CDP attach first (real profile).
            let mut attach_ws: Option<(String, u16)> = None;
            for port in &self.shared.probe_ports {
                if let Ok(ws) = probe_cdp_port(*port).await {
                    if let Ok((_, p)) = validate_cdp_url(&ws) {
                        attach_ws = Some((ws, p));
                        break;
                    }
                }
            }
            if let Some((ws, port)) = attach_ws {
                let conn = CdpConn::connect(&ws).await?;
                let init = RunningInit {
                    browser_id: browser.id.clone(),
                    browser_name: browser.name.clone(),
                    profile_id: selected.id.clone(),
                    profile_name: selected.name.clone(),
                    profile_path: selected.path.clone(),
                    profile_mode: "real",
                    profile_note: Some(format!(
                        "profile '{}' is locked; attached to the already-running {} through localhost CDP",
                        selected.id, browser.name
                    )),
                    requested_profile_id: cfg.profile_id.clone(),
                    profile_locked: true,
                    display: "existing".to_string(),
                    display_note: Some(
                        "already-running browser had its own display mode".to_string(),
                    ),
                    attached: true,
                    pid: None,
                };
                install_running(
                    &self.shared,
                    &mut st,
                    conn,
                    "127.0.0.1".to_string(),
                    port,
                    init,
                    None,
                )
                .await?;
                st.last_launch = None;
                st.last_attach = Some(AttachConfig {
                    port: Some(port),
                    ws_url: None,
                    browser_id: Some(browser.id.clone()),
                    profile_id: Some(selected.id.clone()),
                });
                st.last_profile_mode = "real";
                return Ok(build_info(&st));
            }
            if !cfg.allow_fallback {
                let pid_note = selected
                    .lock_pid
                    .map(|p| format!(" by pid {p}"))
                    .unwrap_or_default();
                return Err(BrowserError::new(
                    "profile_locked",
                    format!(
                        "profile '{}' is locked{pid_note} and no localhost CDP endpoint answered; pass allow_fallback=true to start a clearly labelled fallback profile (the real profile is never switched silently)",
                        selected.id
                    ),
                ));
            }
            use_fallback = true;
        }
        let (user_data_dir, profile_path, profile_id, profile_name) = if use_fallback {
            let fb_root = fallback_root(&profile_root);
            let fb_profile = fb_root.join("Default");
            std::fs::create_dir_all(&fb_profile).map_err(|e| {
                BrowserError::new(
                    "launch_failed",
                    format!("could not create fallback profile directory: {e}"),
                )
            })?;
            let pid_note = selected
                .lock_pid
                .map(|p| format!(" (pid {p})"))
                .unwrap_or_default();
            profile_mode = "fallback";
            requested_profile_id = Some(selected.id.clone());
            profile_note = Some(format!(
                "real profile '{}' is locked{pid_note}; started a labelled FALLBACK profile because allow_fallback was set and CDP attach was not available. This fallback is a fresh profile and is not signed in to your accounts.",
                selected.id
            ));
            (
                fb_root,
                fb_profile.to_string_lossy().to_string(),
                "Default".to_string(),
                "Fallback profile (not your real profile)".to_string(),
            )
        } else {
            (
                profile_root.clone(),
                selected.path.clone(),
                selected.id.clone(),
                selected.name.clone(),
            )
        };
        let args = launch_args(&user_data_dir, &display, width, height);
        let spec = LaunchSpec {
            program: browser_path,
            args,
            user_data_dir: user_data_dir.clone(),
            browser_id: browser.id.clone(),
        };
        // A previous run can leave a stale DevToolsActivePort behind. Remove it
        // before spawning so a new launch never reads an old, dead CDP port.
        let port_file = user_data_dir.join("DevToolsActivePort");
        if port_file.exists() {
            let _ = std::fs::remove_file(&port_file);
        }
        let mut child = match &self.shared.launcher {
            Some(launcher) => launcher(&spec)?,
            None => spawn_browser(&spec)?,
        };
        let pid = child
            .id()
            .ok_or_else(|| BrowserError::new("launch_failed", "browser process has no pid"))?;
        if let Some(dir) = &self.shared.state_dir {
            let _ = registry::register_child_owned(
                dir,
                pid,
                &format!("browser:{}", cfg.browser_id),
                "browser",
            );
        }
        let (port, ws_path) = match wait_for_cdp_endpoint(&port_file, &mut child).await {
            Ok(v) => v,
            Err(err) => {
                kill_tree_blocking(pid, self.shared.state_dir.clone());
                return Err(err);
            }
        };
        let ws_url = cdp_ws_url_from_port(port, &ws_path);
        let conn = match CdpConn::connect(&ws_url).await {
            Ok(conn) => conn,
            Err(err) => {
                kill_tree_blocking(pid, self.shared.state_dir.clone());
                return Err(err);
            }
        };
        let init = RunningInit {
            browser_id: browser.id.clone(),
            browser_name: browser.name.clone(),
            profile_id,
            profile_name,
            profile_path,
            profile_mode,
            profile_note,
            requested_profile_id,
            profile_locked: selected.locked,
            display,
            display_note,
            attached: false,
            pid: Some(pid),
        };
        if let Err(err) = install_running(
            &self.shared,
            &mut st,
            conn,
            "127.0.0.1".to_string(),
            port,
            init,
            Some(child),
        )
        .await
        {
            kill_tree_blocking(pid, self.shared.state_dir.clone());
            return Err(err);
        }
        if st.quality_mode == "auto" {
            st.quality_preset = "balanced";
            st.auto = AutoQuality::new("balanced");
        } else {
            st.quality_preset = st.quality_mode;
        }
        st.last_launch = Some(cfg);
        st.last_attach = None;
        st.last_profile_mode = profile_mode;
        Ok(build_info(&st))
    }

    pub async fn attach(&self, req: AttachRequest) -> Result<BrowserSessionInfo, BrowserError> {
        self.attach_inner(AttachConfig {
            port: req.port,
            ws_url: req.ws_url,
            browser_id: req.browser_id,
            profile_id: req.profile_id,
        })
        .await
    }

    async fn attach_inner(
        &self,
        cfg: AttachConfig,
    ) -> Result<BrowserSessionInfo, BrowserError> {
        let mut st = self.shared.state.lock().await;
        if matches!(&st.phase, Phase::Running(_)) {
            return Ok(build_info(&st));
        }
        let (ws_url, port) = if let Some(ws) = cfg.ws_url.clone() {
            let (_, port) = validate_cdp_url(&ws)?;
            (ws, port)
        } else if let Some(port) = cfg.port {
            let ws = probe_cdp_port(port).await?;
            (ws, port)
        } else {
            let mut found = None;
            for p in &self.shared.probe_ports {
                if let Ok(ws) = probe_cdp_port(*p).await {
                    if let Ok((_, port)) = validate_cdp_url(&ws) {
                        found = Some((ws, port));
                        break;
                    }
                }
            }
            found.ok_or_else(|| {
                BrowserError::new(
                    "cdp_unreachable",
                    format!(
                        "no localhost CDP endpoint answered on ports {:?}",
                        self.shared.probe_ports
                    ),
                )
            })?
        };
        let conn = CdpConn::connect(&ws_url).await?;
        let product = conn
            .call("Browser.getVersion", json!({}), None)
            .await
            .ok()
            .and_then(|v| {
                v.get("product")
                    .and_then(|p| p.as_str())
                    .map(|s| s.to_string())
            });
        let (browser_id, browser_name) = infer_browser(product.as_deref(), cfg.browser_id.as_deref());
        let env = self.shared.env.clone();
        let browsers = tokio::task::spawn_blocking(move || detect_browsers(&env))
            .await
            .unwrap_or_default();
        let mut profile_id = None;
        let mut profile_name = None;
        let mut profile_path = String::new();
        let mut profile_mode: &'static str = "existing";
        let mut profile_note = Some(
            "attached to an already-running browser; profile is owned by that browser".to_string(),
        );
        let mut profile_locked = false;
        if let Some(b) = browsers
            .iter()
            .find(|b| Some(&b.id) == cfg.browser_id.as_ref() || b.id == browser_id)
        {
            let prof = match &cfg.profile_id {
                Some(id) => b.profiles.iter().find(|p| &p.id == id && !p.is_fallback),
                None => b.profiles.iter().find(|p| p.is_default && !p.is_fallback),
            };
            if let Some(p) = prof {
                profile_id = Some(p.id.clone());
                profile_name = Some(p.name.clone());
                profile_path = p.path.clone();
                profile_mode = "real";
                profile_locked = p.locked;
                profile_note = Some(
                    "attached to an already-running browser through localhost CDP; real profile"
                        .to_string(),
                );
            }
        }
        let init = RunningInit {
            browser_id,
            browser_name,
            profile_id: profile_id.unwrap_or_else(|| "existing".to_string()),
            profile_name: profile_name.unwrap_or_else(|| "Existing browser profile".to_string()),
            profile_path,
            profile_mode,
            profile_note,
            requested_profile_id: cfg.profile_id.clone(),
            profile_locked,
            display: "existing".to_string(),
            display_note: Some("already-running browser had its own display mode".to_string()),
            attached: true,
            pid: None,
        };
        install_running(
            &self.shared,
            &mut st,
            conn,
            "127.0.0.1".to_string(),
            port,
            init,
            None,
        )
        .await?;
        st.last_launch = None;
        st.last_attach = Some(cfg);
        st.last_profile_mode = profile_mode;
        Ok(build_info(&st))
    }

    pub async fn tabs(
        &self,
        action: &str,
        tab_id: Option<String>,
        url: Option<String>,
    ) -> Result<TabsOutcome, BrowserError> {
        let action = action.trim().to_lowercase();
        let mut st = self.shared.state.lock().await;
        let Phase::Running(r) = &mut st.phase else {
            return Err(BrowserError::new("not_running", "no browser is running"));
        };
        match action.as_str() {
            "list" => {
                refresh_tabs(r).await?;
            }
            "switch" => {
                let id = tab_id.clone().ok_or_else(|| {
                    BrowserError::new("invalid_request", "tab_id is required for switch")
                })?;
                refresh_tabs(r).await?;
                if !r.tabs.iter().any(|t| t.tab_id == id) {
                    return Err(BrowserError::new(
                        "tab_not_found",
                        format!("unknown tab: {id}"),
                    ));
                }
                ensure_session(r, &id).await?;
                r.cdp
                    .call("Target.activateTarget", json!({ "targetId": id }), None)
                    .await?;
                r.active_tab_id = Some(id.clone());
                let session = r.sessions.get(&id).cloned();
                if let Some(sess) = session {
                    let _ = r.cdp.call("Page.bringToFront", json!({}), Some(&sess)).await;
                }
                refresh_tabs(r).await?;
            }
            "open" => {
                let target_url = match url {
                    Some(u) => normalize_url(&u)?,
                    None => "about:blank".to_string(),
                };
                let value = r
                    .cdp
                    .call("Target.createTarget", json!({ "url": target_url }), None)
                    .await?;
                let id = value
                    .get("targetId")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| {
                        BrowserError::new("cdp_error", "Target.createTarget returned no targetId")
                    })?
                    .to_string();
                let _ = ensure_session(r, &id).await;
                r.active_tab_id = Some(id.clone());
                let _ = r
                    .cdp
                    .call("Target.activateTarget", json!({ "targetId": id }), None)
                    .await;
                refresh_tabs(r).await?;
                if !r.tabs.iter().any(|t| t.tab_id == id) {
                    r.tabs.push(BrowserTab {
                        tab_id: id.clone(),
                        title: String::new(),
                        url: target_url,
                        active: true,
                    });
                    r.active_tab_id = Some(id);
                }
                let active = r.active_tab_id.clone();
                for t in &mut r.tabs {
                    t.active = Some(&t.tab_id) == active.as_ref();
                }
            }
            "close" => {
                let id = tab_id.clone().ok_or_else(|| {
                    BrowserError::new("invalid_request", "tab_id is required for close")
                })?;
                refresh_tabs(r).await?;
                if !r.tabs.iter().any(|t| t.tab_id == id) {
                    return Err(BrowserError::new(
                        "tab_not_found",
                        format!("unknown tab: {id}"),
                    ));
                }
                r.cdp
                    .call("Target.closeTarget", json!({ "targetId": id }), None)
                    .await?;
                r.sessions.remove(&id);
                if r.active_tab_id.as_deref() == Some(id.as_str()) {
                    r.active_tab_id = None;
                }
                refresh_tabs(r).await?;
            }
            other => {
                return Err(BrowserError::new(
                    "invalid_request",
                    format!("unknown tabs action: {other}"),
                ))
            }
        }
        let active = r.active_tab_id.clone();
        let tabs = r
            .tabs
            .iter()
            .map(|t| BrowserTab {
                active: Some(&t.tab_id) == active.as_ref(),
                ..t.clone()
            })
            .collect();
        Ok(TabsOutcome {
            tabs,
            active_tab_id: active,
        })
    }

    async fn navigation_history(
        cdp: &Arc<CdpConn>,
        session: &str,
    ) -> Result<(Vec<(i64, String)>, i64), BrowserError> {
        let value = cdp
            .call("Page.getNavigationHistory", json!({}), Some(session))
            .await?;
        let current = value
            .get("currentIndex")
            .and_then(|v| v.as_i64())
            .unwrap_or(0);
        let mut entries = Vec::new();
        if let Some(arr) = value.get("entries").and_then(|v| v.as_array()) {
            for e in arr {
                if let (Some(id), Some(url)) = (
                    e.get("id").and_then(|v| v.as_i64()),
                    e.get("url").and_then(|v| v.as_str()),
                ) {
                    entries.push((id, url.to_string()));
                }
            }
        }
        Ok((entries, current))
    }

    pub async fn navigate(
        &self,
        tab_id: Option<String>,
        action: &str,
        url: Option<String>,
    ) -> Result<NavigateOutcome, BrowserError> {
        let action = match action.trim().to_lowercase().as_str() {
            "goto" | "navigate" => "goto",
            "back" => "back",
            "forward" => "forward",
            "reload" => "reload",
            other => {
                return Err(BrowserError::new(
                    "invalid_request",
                    format!("unknown navigation action: {other}"),
                ))
            }
        };
        let mut st = self.shared.state.lock().await;
        let Phase::Running(r) = &mut st.phase else {
            return Err(BrowserError::new("not_running", "no browser is running"));
        };
        refresh_tabs(r).await?;
        let target_tab = tab_id
            .clone()
            .or_else(|| r.active_tab_id.clone())
            .or_else(|| r.tabs.first().map(|t| t.tab_id.clone()))
            .ok_or_else(|| BrowserError::new("no_tabs", "browser has no page tabs"))?;
        if !r.tabs.iter().any(|t| t.tab_id == target_tab) {
            return Err(BrowserError::new(
                "tab_not_found",
                format!("unknown tab: {target_tab}"),
            ));
        }
        let session = ensure_session(r, &target_tab).await?;
        let mut can_go_back = false;
        let mut can_go_forward = false;
        match action {
            "goto" => {
                let raw = url.ok_or_else(|| {
                    BrowserError::new("invalid_url", "url is required for goto")
                })?;
                let normalized = normalize_url(&raw)?;
                let value = r
                    .cdp
                    .call("Page.navigate", json!({ "url": normalized }), Some(&session))
                    .await?;
                if let Some(err_text) = value.get("errorText").and_then(|v| v.as_str()) {
                    if !err_text.is_empty() {
                        return Err(BrowserError::new(
                            "navigation_failed",
                            format!("navigation failed: {err_text}"),
                        ));
                    }
                }
                if let Some(t) = r.tabs.iter_mut().find(|t| t.tab_id == target_tab) {
                    t.url = normalized.clone();
                }
                refresh_tabs(r).await?;
                if let Ok((entries, current)) = Self::navigation_history(&r.cdp, &session).await {
                    can_go_back = current > 0;
                    can_go_forward = (current + 1) < entries.len() as i64;
                }
            }
            "back" | "forward" => {
                let (entries, current) = Self::navigation_history(&r.cdp, &session).await?;
                let delta: i64 = if action == "back" { -1 } else { 1 };
                let target = current + delta;
                if target < 0 || target >= entries.len() as i64 {
                    return Err(BrowserError::new(
                        "no_history",
                        format!(
                            "cannot go {action}: no more history entries in that direction"
                        ),
                    ));
                }
                let entry_id = entries[target as usize].0;
                let entry_url = entries[target as usize].1.clone();
                r.cdp
                    .call(
                        "Page.navigateToHistoryEntry",
                        json!({ "entryId": entry_id }),
                        Some(&session),
                    )
                    .await?;
                if let Some(t) = r.tabs.iter_mut().find(|t| t.tab_id == target_tab) {
                    t.url = entry_url;
                }
                refresh_tabs(r).await?;
                can_go_back = target > 0;
                can_go_forward = (target + 1) < entries.len() as i64;
            }
            "reload" => {
                r.cdp
                    .call("Page.reload", json!({}), Some(&session))
                    .await?;
                refresh_tabs(r).await?;
                if let Ok((entries, current)) = Self::navigation_history(&r.cdp, &session).await {
                    can_go_back = current > 0;
                    can_go_forward = (current + 1) < entries.len() as i64;
                }
            }
            _ => unreachable!(),
        }
        let result_url = r
            .tabs
            .iter()
            .find(|t| t.tab_id == target_tab)
            .map(|t| t.url.clone())
            .unwrap_or_default();
        Ok(NavigateOutcome {
            tab_id: target_tab,
            action: action.to_string(),
            url: result_url,
            can_go_back,
            can_go_forward,
        })
    }

    pub async fn input(
        &self,
        tab_id: Option<String>,
        event: BrowserInputEvent,
    ) -> Result<(), BrowserError> {
        let commands = encode_input(&event)?;
        let mut st = self.shared.state.lock().await;
        let Phase::Running(r) = &mut st.phase else {
            return Err(BrowserError::new("not_running", "no browser is running"));
        };
        let target_tab = tab_id
            .or_else(|| r.active_tab_id.clone())
            .or_else(|| r.tabs.first().map(|t| t.tab_id.clone()))
            .ok_or_else(|| BrowserError::new("no_tabs", "browser has no page tabs"))?;
        if !r.tabs.iter().any(|t| t.tab_id == target_tab) {
            return Err(BrowserError::new(
                "tab_not_found",
                format!("unknown tab: {target_tab}"),
            ));
        }
        let session = ensure_session(r, &target_tab).await?;
        for cmd in commands {
            r.cdp
                .call(cmd.method, cmd.params, Some(&session))
                .await?;
        }
        Ok(())
    }

    /// One JPEG screenshot of a tab through CDP `Page.captureScreenshot`.
    pub async fn screenshot(
        &self,
        tab_id: Option<String>,
    ) -> Result<ScreenshotOutcome, BrowserError> {
        let mut st = self.shared.state.lock().await;
        let Phase::Running(r) = &mut st.phase else {
            return Err(BrowserError::new("not_running", "no browser is running"));
        };
        refresh_tabs(r).await?;
        let target_tab = tab_id
            .or_else(|| r.active_tab_id.clone())
            .or_else(|| r.tabs.first().map(|t| t.tab_id.clone()))
            .ok_or_else(|| BrowserError::new("no_tabs", "browser has no page tabs"))?;
        if !r.tabs.iter().any(|t| t.tab_id == target_tab) {
            return Err(BrowserError::new(
                "tab_not_found",
                format!("unknown tab: {target_tab}"),
            ));
        }
        let session = ensure_session(r, &target_tab).await?;
        let value = r
            .cdp
            .call(
                "Page.captureScreenshot",
                json!({ "format": "jpeg", "quality": 80 }),
                Some(&session),
            )
            .await?;
        let data = value
            .get("data")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                BrowserError::new("cdp_error", "Page.captureScreenshot returned no image data")
            })?
            .to_string();
        Ok(ScreenshotOutcome {
            tab_id: target_tab,
            format: "jpeg".to_string(),
            data_b64: data,
        })
    }

    pub async fn set_quality(
        &self,
        mode: &str,
        preset_override: Option<&str>,
    ) -> Result<QualityOutcome, BrowserError> {
        let raw_mode = mode.trim().to_lowercase();
        if !matches!(raw_mode.as_str(), "smooth" | "balanced" | "sharp" | "auto") {
            return Err(BrowserError::new(
                "invalid_request",
                format!("unknown quality mode: {mode}"),
            ));
        }
        let normalized_mode = normalize_quality_mode(&raw_mode);
        let mut st = self.shared.state.lock().await;
        let preset: &'static str = if normalized_mode == "auto" {
            match preset_override {
                Some(p) => normalize_preset(p),
                None => match st.quality_preset {
                    "smooth" => "smooth",
                    "sharp" => "sharp",
                    _ => "balanced",
                },
            }
        } else {
            normalized_mode
        };
        let settings = preset_settings(preset);
        st.quality_mode = normalized_mode;
        st.quality_preset = preset;
        if normalized_mode == "auto" {
            st.auto = AutoQuality::new(preset);
        }
        if let Phase::Running(r) = &mut st.phase {
            r.throttle.set_fps(settings.fps);
            if r.screencast_enabled {
                let tab_id = r
                    .active_tab_id
                    .clone()
                    .or_else(|| r.tabs.first().map(|t| t.tab_id.clone()));
                if let Some(tab_id) = tab_id {
                    if let Ok(session) = ensure_session(r, &tab_id).await {
                        let _ = r
                            .cdp
                            .call(
                                "Page.startScreencast",
                                screencast_params(&settings),
                                Some(&session),
                            )
                            .await;
                    }
                }
            }
            if normalized_mode == "auto" && r.screencast_enabled {
                restart_auto_task(&self.shared, r);
            } else if let Some(h) = r.auto_task.take() {
                h.abort();
            }
        }
        Ok(QualityOutcome {
            mode: normalized_mode.to_string(),
            preset: preset.to_string(),
            quality: settings,
            auto: normalized_mode == "auto",
        })
    }

    pub async fn start_screencast(&self) -> Result<bool, BrowserError> {
        let mut st = self.shared.state.lock().await;
        let preset = st.quality_preset;
        let mode = st.quality_mode;
        let settings = preset_settings(preset);
        self.shared.frame_slot.clear();
        let shared = self.shared.clone();
        let Phase::Running(r) = &mut st.phase else {
            return Err(BrowserError::new("not_running", "no browser is running"));
        };
        let tab_id = r
            .active_tab_id
            .clone()
            .or_else(|| r.tabs.first().map(|t| t.tab_id.clone()))
            .ok_or_else(|| BrowserError::new("no_tabs", "browser has no page tabs to stream"))?;
        let session = ensure_session(r, &tab_id).await?;
        r.throttle.set_fps(settings.fps);
        r.cdp
            .call(
                "Page.startScreencast",
                screencast_params(&settings),
                Some(&session),
            )
            .await?;
        r.screencast_enabled = true;
        if mode == "auto" {
            restart_auto_task(&shared, r);
        } else if let Some(h) = r.auto_task.take() {
            h.abort();
        }
        Ok(true)
    }

    pub async fn stop_screencast(&self) -> bool {
        let mut st = self.shared.state.lock().await;
        self.shared.frame_slot.clear();
        if let Phase::Running(r) = &mut st.phase {
            if let Some(h) = r.auto_task.take() {
                h.abort();
            }
            if r.screencast_enabled {
                r.screencast_enabled = false;
                let tab_id = r
                    .active_tab_id
                    .clone()
                    .or_else(|| r.tabs.first().map(|t| t.tab_id.clone()));
                let session = tab_id.and_then(|t| r.sessions.get(&t).cloned());
                if let Some(sess) = session {
                    let _ = timeout(
                        Duration::from_millis(500),
                        r.cdp
                            .call("Page.stopScreencast", json!({}), Some(&sess)),
                    )
                    .await;
                }
            }
        }
        false
    }

    pub async fn relaunch(&self) -> Result<BrowserSessionInfo, BrowserError> {
        let (launch_cfg, attach_cfg, old_pid, old_attached, force_fallback) = {
            let mut st = self.shared.state.lock().await;
            if matches!(&st.phase, Phase::Running(_)) {
                return Err(BrowserError::new(
                    "already_running",
                    "a browser is already running; close it before relaunching",
                ));
            }
            let launch = st.last_launch.clone();
            let attach = st.last_attach.clone();
            if launch.is_none() && attach.is_none() {
                return Err(BrowserError::new(
                    "relaunch_unavailable",
                    "no previous browser launch to relaunch",
                ));
            }
            let force_fallback = st.last_profile_mode == "fallback";
            let replaced = std::mem::replace(&mut st.phase, Phase::Idle);
            let (old_pid, old_attached) = match replaced {
                Phase::Crashed(c) => (c.pid, c.attached),
                other => {
                    st.phase = other;
                    (None, false)
                }
            };
            (launch, attach, old_pid, old_attached, force_fallback)
        };
        if let Some(pid) = old_pid {
            if !old_attached {
                let dir = self.shared.state_dir.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    if registry::process_tree_alive(pid, Some(pid as i32)) {
                        registry::terminate_tree(pid, Some(pid as i32));
                    }
                    if let Some(d) = dir {
                        let _ = registry::deregister_child(&d, pid);
                    }
                })
                .await;
            }
        }
        if let Some(cfg) = launch_cfg {
            let req = LaunchRequest {
                browser_id: cfg.browser_id,
                profile_id: cfg.profile_id,
                allow_fallback: cfg.allow_fallback,
                headless: cfg.headless,
                window_width: Some(cfg.window_width),
                window_height: Some(cfg.window_height),
            };
            return self.launch_inner(req, force_fallback).await;
        }
        if let Some(cfg) = attach_cfg {
            return self.attach_inner(cfg).await;
        }
        Err(BrowserError::new(
            "relaunch_unavailable",
            "no previous browser launch to relaunch",
        ))
    }

    pub async fn close(&self) -> Result<CloseOutcome, BrowserError> {
        let shared = self.shared.clone();
        let mut st = shared.state.lock().await;
        let (cdp, attached, pid, port, mode) = {
            let Phase::Running(r) = &mut st.phase else {
                return Err(BrowserError::new("not_running", "no browser is running"));
            };
            if r.closing {
                return Err(BrowserError::new(
                    "already_closing",
                    "browser close is already in progress",
                ));
            }
            r.closing = true;
            shared.frame_slot.clear();
            if let Some(h) = r.auto_task.take() {
                h.abort();
            }
            (
                r.cdp.clone(),
                r.attached,
                r.pid,
                r.cdp_port,
                if r.attached { "attached" } else { "launched" },
            )
        };
        let _ = timeout(
            Duration::from_millis(500),
            cdp.call("Browser.close", json!({}), None),
        )
        .await;
        let mut verified = true;
        let mut message = None;
        if attached {
            let deadline = Instant::now() + Duration::from_millis(BROWSER_CLOSE_GRACE_MS);
            let mut still_up = true;
            while Instant::now() < deadline {
                if probe_cdp_port(port).await.is_err() {
                    still_up = false;
                    break;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            verified = !still_up;
            if !verified {
                message = Some(format!(
                    "attached browser at 127.0.0.1:{port} still answers CDP after Browser.close"
                ));
            }
        } else if let Some(pid) = pid {
            let dir = shared.state_dir.clone();
            verified = tokio::task::spawn_blocking(move || kill_tree_blocking(pid, dir))
                .await
                .unwrap_or(false);
            if !verified {
                message = Some(format!(
                    "browser process tree for pid {pid} could not be verified gone"
                ));
            }
        }
        if !verified {
            if let Phase::Running(r) = &mut st.phase {
                r.closing = false;
            }
            return Err(BrowserError::new(
                "close_not_verified",
                message.unwrap_or_else(|| "browser close could not be verified".to_string()),
            ));
        }
        cdp.shutdown();
        let old = std::mem::replace(&mut st.phase, Phase::Idle);
        if let Phase::Running(r) = old {
            if let Some(h) = r.event_task {
                h.abort();
            }
            if let Some(h) = r.watcher_task {
                h.abort();
            }
        }
        st.last_launch = None;
        st.last_attach = None;
        st.last_profile_mode = "none";
        Ok(CloseOutcome {
            closed: true,
            verified: true,
            mode: mode.to_string(),
            pid,
            message: None,
        })
    }

    /// Node shutdown cleanup. Closes a launched browser tree; an attached
    /// browser belongs to the user and is left running (CDP socket only closes).
    pub async fn shutdown(&self) {
        let shared = self.shared.clone();
        let mut st = shared.state.lock().await;
        let old = std::mem::replace(&mut st.phase, Phase::Idle);
        if let Phase::Running(mut r) = old {
            r.closing = true;
            shared.frame_slot.clear();
            if let Some(h) = r.auto_task.take() {
                h.abort();
            }
            let cdp = r.cdp.clone();
            if !r.attached {
                let _ = timeout(
                    Duration::from_millis(300),
                    cdp.call("Browser.close", json!({}), None),
                )
                .await;
            }
            cdp.shutdown();
            if let Some(h) = r.event_task.take() {
                h.abort();
            }
            if let Some(h) = r.watcher_task.take() {
                h.abort();
            }
            if !r.attached {
                if let Some(pid) = r.pid {
                    let dir = shared.state_dir.clone();
                    let _ = tokio::task::spawn_blocking(move || kill_tree_blocking(pid, dir)).await;
                }
            }
        }
        st.last_launch = None;
        st.last_attach = None;
    }
}

fn restart_auto_task(shared: &Arc<Shared>, r: &mut RunningBrowser) {
    if let Some(h) = r.auto_task.take() {
        h.abort();
    }
    let cdp = r.cdp.clone();
    let Some(tab_id) = r
        .active_tab_id
        .clone()
        .or_else(|| r.tabs.first().map(|t| t.tab_id.clone()))
    else {
        return;
    };
    let session = r.sessions.get(&tab_id).cloned();
    let counters = r.counters.clone();
    let events = shared.events.clone();
    let shared = shared.clone();
    r.auto_task = Some(tokio::spawn(async move {
        let mut ticker = tokio::time::interval(Duration::from_millis(AUTO_EVAL_INTERVAL_MS));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        ticker.tick().await;
        let mut prev_published = counters.published.load(Ordering::SeqCst);
        let mut prev_dropped = counters.dropped.load(Ordering::SeqCst);
        let mut prev_bytes = counters.bytes.load(Ordering::SeqCst);
        loop {
            ticker.tick().await;
            {
                let st = shared.state.lock().await;
                if st.quality_mode != "auto" {
                    break;
                }
                let streaming = matches!(&st.phase, Phase::Running(rr) if rr.screencast_enabled);
                if !streaming {
                    break;
                }
            }
            let started = Instant::now();
            let ping = cdp
                .call(
                    "Runtime.evaluate",
                    json!({ "expression": "1", "returnByValue": true }),
                    session.as_deref(),
                )
                .await;
            if ping.is_err() {
                break;
            }
            let latency_ms = started.elapsed().as_millis() as f32;
            let published = counters.published.load(Ordering::SeqCst);
            let dropped = counters.dropped.load(Ordering::SeqCst);
            let bytes = counters.bytes.load(Ordering::SeqCst);
            let d_pub = published.saturating_sub(prev_published) as f32;
            let d_drop = dropped.saturating_sub(prev_dropped) as f32;
            let d_bytes = bytes.saturating_sub(prev_bytes) as f64;
            prev_published = published;
            prev_dropped = dropped;
            prev_bytes = bytes;
            let secs = AUTO_EVAL_INTERVAL_MS as f64 / 1000.0;
            let total = d_pub + d_drop;
            let sample = AutoSample {
                delivered_fps: (d_pub as f64 / secs) as f32,
                bytes_per_sec: d_bytes / secs,
                latency_ms,
                drop_ratio: if total > 0.0 { d_drop / total } else { 0.0 },
            };
            let changed = {
                let mut st = shared.state.lock().await;
                if st.quality_mode != "auto" {
                    break;
                }
                let Some((new_preset, reason)) = st.auto.evaluate(sample) else {
                    continue;
                };
                let settings = preset_settings(new_preset);
                st.quality_preset = new_preset;
                let active_session = if let Phase::Running(rr) = &mut st.phase {
                    rr.throttle.set_fps(settings.fps);
                    rr.sessions.get(&tab_id).cloned()
                } else {
                    None
                };
                Some((new_preset.to_string(), reason.to_string(), settings, active_session))
            };
            if let Some((preset, reason, settings, active_session)) = changed {
                if let Some(sess) = active_session {
                    let _ = cdp
                        .call(
                            "Page.startScreencast",
                            screencast_params(&settings),
                            Some(&sess),
                        )
                        .await;
                }
                let _ = events.send(BrowserServiceEvent::QualityChanged {
                    mode: "auto".to_string(),
                    preset,
                    quality: settings,
                    reason,
                });
            }
        }
    }));
}

// ---- per-connection session ------------------------------------------------

fn browser_request_id(msg: &PanelMessage) -> Option<String> {
    match msg {
        PanelMessage::BrowserDetect { request_id }
        | PanelMessage::BrowserLaunch { request_id, .. }
        | PanelMessage::BrowserAttach { request_id, .. }
        | PanelMessage::BrowserRelaunch { request_id }
        | PanelMessage::BrowserClose { request_id }
        | PanelMessage::BrowserStatus { request_id }
        | PanelMessage::BrowserTabs { request_id, .. }
        | PanelMessage::BrowserNavigate { request_id, .. }
        | PanelMessage::BrowserInput { request_id, .. }
        | PanelMessage::BrowserQuality { request_id, .. }
        | PanelMessage::BrowserScreencast { request_id, .. }
        | PanelMessage::BrowserScreenshot { request_id, .. } => request_id.clone(),
        _ => None,
    }
}

/// Per-panel-connection browser relay. Frames go through a latest-frame slot
/// and a bounded send; input uses its own channel so it never waits behind
/// frames or other browser commands. Stopping the session ends the screencast
/// relay only; the browser keeps running.
pub struct BrowserSession {
    input_tx: mpsc::Sender<PanelMessage>,
    cmd_tx: mpsc::Sender<PanelMessage>,
    ws_tx: mpsc::Sender<Message>,
    service: Arc<BrowserService>,
    tasks: Vec<JoinHandle<()>>,
}

impl BrowserSession {
    pub fn start(service: Arc<BrowserService>, ws_tx: mpsc::Sender<Message>) -> Self {
        let (input_tx, mut input_rx) = mpsc::channel::<PanelMessage>(INPUT_QUEUE_CAPACITY);
        let (cmd_tx, mut cmd_rx) = mpsc::channel::<PanelMessage>(COMMAND_QUEUE_CAPACITY);

        // Frame pump: only the latest frame is kept; stale frames are dropped.
        let slot = service.frame_slot();
        let pump_tx = ws_tx.clone();
        let pump = tokio::spawn(async move {
            loop {
                let frame = match slot.take() {
                    Some(frame) => frame,
                    None => {
                        slot.notified().await;
                        continue;
                    }
                };
                // If the shared WebSocket queue is already busy, drop this stale
                // frame instead of adding delay.
                if pump_tx.capacity() < 256 {
                    slot.note_dropped();
                    continue;
                }
                let bytes = encode_browser_frame(&frame);
                if pump_tx.try_send(Message::Binary(bytes.into())).is_err() {
                    slot.note_dropped();
                }
            }
        });

        // Service pushes: crash state and Auto quality changes.
        let mut events_rx = service.subscribe_events();
        let events_tx = ws_tx.clone();
        let event_task = tokio::spawn(async move {
            loop {
                let msg = match events_rx.recv().await {
                    Ok(BrowserServiceEvent::Crashed {
                        reason,
                        message,
                        exit_code,
                    }) => NodeMessage::BrowserCrashed {
                        reason,
                        message,
                        exit_code,
                    },
                    Ok(BrowserServiceEvent::QualityChanged {
                        mode,
                        preset,
                        quality,
                        reason,
                    }) => NodeMessage::BrowserQualityChanged {
                        mode,
                        preset,
                        quality,
                        reason,
                    },
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => break,
                };
                let Ok(text) = serde_json::to_string(&msg) else {
                    continue;
                };
                let _ = events_tx.send(Message::Text(text.into())).await;
            }
        });

        let actor_service = service.clone();
        let actor_tx = ws_tx.clone();
        let actor = tokio::spawn(async move {
            loop {
                tokio::select! {
                    biased;
                    Some(msg) = input_rx.recv() => {
                        handle_browser_panel_message(&actor_service, &actor_tx, msg).await;
                    }
                    Some(msg) = cmd_rx.recv() => {
                        handle_browser_panel_message(&actor_service, &actor_tx, msg).await;
                    }
                    else => break,
                }
            }
        });

        Self {
            input_tx,
            cmd_tx,
            ws_tx,
            service,
            tasks: vec![pump, event_task, actor],
        }
    }

    /// Routes a panel message. Returns `Some(msg)` when this is not a browser
    /// message; browser messages are queued (input on the priority channel) and
    /// `None` is returned.
    pub fn route(&self, msg: PanelMessage) -> Option<PanelMessage> {
        let is_input = matches!(&msg, PanelMessage::BrowserInput { .. });
        let is_cmd = matches!(
            &msg,
            PanelMessage::BrowserDetect { .. }
                | PanelMessage::BrowserLaunch { .. }
                | PanelMessage::BrowserAttach { .. }
                | PanelMessage::BrowserRelaunch { .. }
                | PanelMessage::BrowserClose { .. }
                | PanelMessage::BrowserStatus { .. }
                | PanelMessage::BrowserTabs { .. }
                | PanelMessage::BrowserNavigate { .. }
                | PanelMessage::BrowserQuality { .. }
                | PanelMessage::BrowserScreencast { .. }
                | PanelMessage::BrowserScreenshot { .. }
        );
        if !is_input && !is_cmd {
            return Some(msg);
        }
        let request_id = browser_request_id(&msg);
        let sent = if is_input {
            self.input_tx.try_send(msg).is_ok()
        } else {
            self.cmd_tx.try_send(msg).is_ok()
        };
        if !sent {
            let _ = send_node_json(
                &self.ws_tx,
                &NodeMessage::BrowserError {
                    request_id,
                    code: "queue_full".to_string(),
                    message: "browser command queue is full; try again".to_string(),
                },
            );
        }
        None
    }

    pub async fn stop(&mut self) {
        for task in self.tasks.drain(..) {
            task.abort();
        }
        self.service.stop_screencast().await;
    }
}

async fn handle_browser_panel_message(
    service: &Arc<BrowserService>,
    ws_tx: &mpsc::Sender<Message>,
    msg: PanelMessage,
) {
    let request_id = browser_request_id(&msg);
    let error_request_id = request_id.clone();
    let outcome: Result<NodeMessage, BrowserError> = match msg {
        PanelMessage::BrowserDetect { request_id } => Ok(NodeMessage::BrowserDetected {
            request_id,
            browsers: service.detect().await,
        }),
        PanelMessage::BrowserLaunch {
            request_id,
            browser_id,
            profile_id,
            allow_fallback,
            headless,
            window_width,
            window_height,
        } => service
            .launch(LaunchRequest {
                browser_id,
                profile_id,
                allow_fallback,
                headless,
                window_width,
                window_height,
            })
            .await
            .map(|session| NodeMessage::BrowserLaunched {
                request_id,
                session,
            }),
        PanelMessage::BrowserAttach {
            request_id,
            port,
            ws_url,
            browser_id,
            profile_id,
        } => service
            .attach(AttachRequest {
                port,
                ws_url,
                browser_id,
                profile_id,
            })
            .await
            .map(|session| NodeMessage::BrowserAttached {
                request_id,
                session,
            }),
        PanelMessage::BrowserRelaunch { request_id } => service
            .relaunch()
            .await
            .map(|session| NodeMessage::BrowserRelaunched {
                request_id,
                session,
            }),
        PanelMessage::BrowserStatus { request_id } => Ok(NodeMessage::BrowserStatusResult {
            request_id,
            session: service.status().await,
        }),
        PanelMessage::BrowserClose { request_id } => service
            .close()
            .await
            .map(|outcome| NodeMessage::BrowserClosed {
                request_id,
                closed: outcome.closed,
                verified: outcome.verified,
                mode: outcome.mode,
                pid: outcome.pid,
                message: outcome.message,
            }),
        PanelMessage::BrowserTabs {
            request_id,
            action,
            tab_id,
            url,
        } => service
            .tabs(&action, tab_id, url)
            .await
            .map(|outcome| NodeMessage::BrowserTabsResult {
                request_id,
                tabs: outcome.tabs,
                active_tab_id: outcome.active_tab_id,
            }),
        PanelMessage::BrowserNavigate {
            request_id,
            tab_id,
            action,
            url,
        } => service
            .navigate(tab_id, &action, url)
            .await
            .map(|outcome| NodeMessage::BrowserNavigated {
                request_id,
                tab_id: outcome.tab_id,
                action: outcome.action,
                url: outcome.url,
                can_go_back: outcome.can_go_back,
                can_go_forward: outcome.can_go_forward,
            }),
        PanelMessage::BrowserInput {
            request_id,
            tab_id,
            event,
        } => service.input(tab_id, event).await.map(|()| {
            NodeMessage::BrowserInputResult {
                request_id,
                ok: true,
            }
        }),
        PanelMessage::BrowserQuality {
            request_id,
            mode,
            preset,
        } => service
            .set_quality(&mode, preset.as_deref())
            .await
            .map(|outcome| NodeMessage::BrowserQualityResult {
                request_id,
                mode: outcome.mode,
                preset: outcome.preset,
                quality: outcome.quality,
                auto: outcome.auto,
            }),
        PanelMessage::BrowserScreencast {
            request_id,
            enabled,
        } => {
            if enabled {
                service
                    .start_screencast()
                    .await
                    .map(|enabled| NodeMessage::BrowserScreencastResult {
                        request_id,
                        enabled,
                    })
            } else {
                service.stop_screencast().await;
                Ok(NodeMessage::BrowserScreencastResult {
                    request_id,
                    enabled: false,
                })
            }
        }
        PanelMessage::BrowserScreenshot { request_id, tab_id } => service
            .screenshot(tab_id)
            .await
            .map(|outcome| NodeMessage::BrowserScreenshotResult {
                request_id,
                tab_id: outcome.tab_id,
                format: outcome.format,
                data_b64: outcome.data_b64,
            }),
        _ => Ok(NodeMessage::BrowserError {
            request_id,
            code: "invalid_request".to_string(),
            message: "not a browser message".to_string(),
        }),
    };
    match outcome {
        Ok(msg) => {
            let _ = send_node_json(ws_tx, &msg);
        }
        Err(err) => {
            let _ = send_node_json(
                ws_tx,
                &NodeMessage::BrowserError {
                    request_id: error_request_id,
                    code: err.code,
                    message: err.message,
                },
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::BrowserTouchPoint;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn temp_home(tag: &str) -> PathBuf {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "pilcrow-browser-{}-{}-{}-{}",
            tag,
            std::process::id(),
            now_ms(),
            COUNTER.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_browser_fixture(home: &Path, locked: bool) -> DetectEnv {
        let bin = home.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let exe = bin.join("brave-browser");
        std::fs::write(&exe, "#!/bin/sh\nexit 0\n").unwrap();
        #[cfg(unix)]
        {
            let mut perms = std::fs::metadata(&exe).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&exe, perms).unwrap();
        }
        let root = home.join(".config/BraveSoftware/Brave-Browser");
        for (dir, name) in [("Default", "Personal"), ("Profile 1", "Work")] {
            let p = root.join(dir);
            std::fs::create_dir_all(&p).unwrap();
            std::fs::write(
                p.join("Preferences"),
                json!({ "profile": { "name": name } }).to_string(),
            )
            .unwrap();
        }
        std::fs::write(
            root.join("Local State"),
            json!({ "profile": { "last_used": "Profile 1" } }).to_string(),
        )
        .unwrap();
        if locked {
            #[cfg(unix)]
            std::os::unix::fs::symlink("testhost-4242", root.join("SingletonLock")).unwrap();
            #[cfg(not(unix))]
            std::fs::write(root.join("lockfile"), b"").unwrap();
        }
        DetectEnv::for_tests(home.to_path_buf(), vec![bin], false)
    }

    #[test]
    fn quality_presets_differ_and_auto_adapts_and_recovers() {
        assert_eq!(PRESET_SMOOTH.fps, 30);
        assert_eq!(PRESET_BALANCED.fps, 20);
        assert_eq!(PRESET_SHARP.fps, 10);
        assert!(PRESET_SMOOTH.fps > PRESET_BALANCED.fps);
        assert!(PRESET_BALANCED.fps > PRESET_SHARP.fps);
        assert!(PRESET_SMOOTH.max_width > 0);
        assert!(PRESET_SMOOTH.max_width < PRESET_BALANCED.max_width);
        assert_eq!(PRESET_SHARP.max_width, 0, "sharp is full resolution");
        assert!(PRESET_SMOOTH.jpeg_quality < PRESET_BALANCED.jpeg_quality);
        assert!(PRESET_BALANCED.jpeg_quality < PRESET_SHARP.jpeg_quality);

        let smooth_params = screencast_params(&PRESET_SMOOTH);
        assert_eq!(smooth_params["quality"], 55);
        assert_eq!(smooth_params["maxWidth"], 1280);
        assert_eq!(smooth_params["maxHeight"], 720);
        let sharp_params = screencast_params(&PRESET_SHARP);
        assert_eq!(sharp_params["quality"], 90);
        assert!(sharp_params.get("maxWidth").is_none());
        assert!(sharp_params.get("maxHeight").is_none());

        let mut auto_q = AutoQuality::new("balanced");
        let bad = AutoSample {
            delivered_fps: 3.0,
            bytes_per_sec: 5_000_000.0,
            latency_ms: 300.0,
            drop_ratio: 0.7,
        };
        assert_eq!(
            auto_q.evaluate(bad),
            Some(("smooth", "throughput_or_latency_high"))
        );
        assert_eq!(auto_q.preset(), "smooth");
        assert_eq!(auto_q.evaluate(bad), None, "smooth is the lowest preset");

        let good = AutoSample {
            delivered_fps: 24.0,
            bytes_per_sec: 400_000.0,
            latency_ms: 20.0,
            drop_ratio: 0.02,
        };
        assert_eq!(auto_q.evaluate(good), None);
        assert_eq!(auto_q.evaluate(good), None);
        assert_eq!(
            auto_q.evaluate(good),
            Some(("balanced", "stable_low_latency")),
            "recovers after 3 healthy windows"
        );
        assert_eq!(auto_q.evaluate(good), None);
        assert_eq!(auto_q.evaluate(good), None);
        assert_eq!(
            auto_q.evaluate(good),
            Some(("sharp", "stable_low_latency"))
        );

        let slow = AutoSample {
            delivered_fps: 20.0,
            bytes_per_sec: 500_000.0,
            latency_ms: 400.0,
            drop_ratio: 0.0,
        };
        assert_eq!(
            auto_q.evaluate(slow),
            Some(("balanced", "throughput_or_latency_high")),
            "latency alone degrades"
        );
    }

    #[test]
    fn frame_throttle_and_latest_slot_drop_stale_frames_never_buffer() {
        let mut throttle = FrameThrottle::new(30);
        assert_eq!(throttle.min_interval_ms(), 33);
        assert!(throttle.accept(1000));
        assert!(!throttle.accept(1010), "too soon: dropped");
        assert!(!throttle.accept(1032));
        assert!(throttle.accept(1033));

        let slot: LatestSlot<BrowserFrame> = LatestSlot::new();
        for seq in 1..=50u32 {
            slot.offer(BrowserFrame {
                seq,
                ts_ms: seq as u64,
                width: 128,
                height: 72,
                data: vec![seq as u8; 64],
            });
        }
        assert_eq!(slot.offered(), 50);
        assert_eq!(slot.dropped(), 49, "stale frames are dropped, not buffered");
        assert!(!slot.is_empty());
        let latest = slot.take().unwrap();
        assert_eq!(latest.seq, 50, "only the latest frame survives");
        assert!(slot.is_empty());

        slot.offer(BrowserFrame {
            seq: 51,
            ts_ms: 0,
            width: 0,
            height: 0,
            data: vec![],
        });
        slot.offer(BrowserFrame {
            seq: 52,
            ts_ms: 0,
            width: 0,
            height: 0,
            data: vec![],
        });
        assert_eq!(slot.dropped(), 50);
        assert_eq!(slot.take().unwrap().seq, 52);
        slot.note_dropped();
        assert_eq!(slot.dropped(), 51);
    }

    #[test]
    fn input_encoding_click_type_scroll_touch_and_special_keys() {
        let click = encode_input(&BrowserInputEvent::Click {
            x: 100.0,
            y: 50.0,
            button: None,
            click_count: None,
            modifiers: vec!["shift".into()],
        })
        .unwrap();
        assert_eq!(click.len(), 2);
        assert_eq!(click[0].method, "Input.dispatchMouseEvent");
        assert_eq!(click[0].params["type"], "mousePressed");
        assert_eq!(click[0].params["x"], 100.0);
        assert_eq!(click[0].params["y"], 50.0);
        assert_eq!(click[0].params["button"], "left");
        assert_eq!(click[0].params["buttons"], 1);
        assert_eq!(click[0].params["clickCount"], 1);
        assert_eq!(click[0].params["modifiers"], 8);
        assert_eq!(click[1].params["type"], "mouseReleased");
        assert_eq!(click[1].params["buttons"], 0);

        let right = encode_input(&BrowserInputEvent::Click {
            x: 1.0,
            y: 2.0,
            button: Some("right".into()),
            click_count: Some(2),
            modifiers: vec![],
        })
        .unwrap();
        assert_eq!(right[0].params["button"], "right");
        assert_eq!(right[0].params["clickCount"], 2);

        let scroll = encode_input(&BrowserInputEvent::Scroll {
            x: 10.0,
            y: 20.0,
            delta_x: 0.0,
            delta_y: -120.0,
            modifiers: vec![],
        })
        .unwrap();
        assert_eq!(scroll[0].params["type"], "mouseWheel");
        assert_eq!(scroll[0].params["deltaY"], -120.0);

        let touch = encode_input(&BrowserInputEvent::Touch {
            phase: "start".into(),
            points: vec![BrowserTouchPoint {
                x: 5.0,
                y: 6.0,
                id: None,
            }],
            modifiers: vec![],
        })
        .unwrap();
        assert_eq!(touch[0].method, "Input.dispatchTouchEvent");
        assert_eq!(touch[0].params["type"], "touchStart");
        assert_eq!(touch[0].params["touchPoints"][0]["id"], 0);
        assert_eq!(touch[0].params["touchPoints"][0]["x"], 5.0);

        let typed = encode_input(&BrowserInputEvent::Type {
            text: "héllo wörld".into(),
        })
        .unwrap();
        assert_eq!(typed[0].method, "Input.insertText");
        assert_eq!(typed[0].params["text"], "héllo wörld");

        let enter = encode_input(&BrowserInputEvent::Key {
            key: "Enter".into(),
            modifiers: vec!["ctrl".into()],
        })
        .unwrap();
        assert_eq!(enter.len(), 2);
        assert_eq!(enter[0].params["type"], "rawKeyDown");
        assert_eq!(enter[0].params["key"], "Enter");
        assert_eq!(enter[0].params["code"], "Enter");
        assert_eq!(enter[0].params["windowsVirtualKeyCode"], 13);
        assert_eq!(enter[0].params["modifiers"], 2);
        assert!(enter[0].params.get("text").is_none());
        assert_eq!(enter[1].params["type"], "keyUp");

        let arrow = encode_input(&BrowserInputEvent::Key {
            key: "ArrowLeft".into(),
            modifiers: vec![],
        })
        .unwrap();
        assert_eq!(arrow[0].params["windowsVirtualKeyCode"], 37);
        assert_eq!(arrow[0].params["code"], "ArrowLeft");
        let f5 = encode_input(&BrowserInputEvent::Key {
            key: "F5".into(),
            modifiers: vec![],
        })
        .unwrap();
        assert_eq!(f5[0].params["windowsVirtualKeyCode"], 116);
        let backspace = encode_input(&BrowserInputEvent::Key {
            key: "Backspace".into(),
            modifiers: vec![],
        })
        .unwrap();
        assert_eq!(backspace[0].params["windowsVirtualKeyCode"], 8);

        let letter = encode_input(&BrowserInputEvent::Key {
            key: "a".into(),
            modifiers: vec!["shift".into()],
        })
        .unwrap();
        assert_eq!(letter[0].params["type"], "keyDown");
        assert_eq!(letter[0].params["key"], "A");
        assert_eq!(letter[0].params["code"], "KeyA");
        assert_eq!(letter[0].params["text"], "A");
        assert_eq!(letter[0].params["windowsVirtualKeyCode"], 65);
        let ctrl_a = encode_input(&BrowserInputEvent::Key {
            key: "a".into(),
            modifiers: vec!["ctrl".into()],
        })
        .unwrap();
        assert_eq!(ctrl_a[0].params["type"], "rawKeyDown");
        assert!(ctrl_a[0].params.get("text").is_none());

        // Invalid input is rejected, never guessed.
        assert_eq!(
            encode_input(&BrowserInputEvent::Click {
                x: f64::NAN,
                y: 1.0,
                button: None,
                click_count: None,
                modifiers: vec![],
            })
            .unwrap_err()
            .code,
            "invalid_input"
        );
        assert_eq!(
            encode_input(&BrowserInputEvent::Key {
                key: "NotAKey".into(),
                modifiers: vec![],
            })
            .unwrap_err()
            .code,
            "invalid_input"
        );
        assert_eq!(
            encode_input(&BrowserInputEvent::Touch {
                phase: "start".into(),
                points: vec![],
                modifiers: vec![],
            })
            .unwrap_err()
            .code,
            "invalid_input"
        );
        assert_eq!(
            encode_input(&BrowserInputEvent::Click {
                x: 1.0,
                y: 1.0,
                button: Some("side".into()),
                click_count: None,
                modifiers: vec![],
            })
            .unwrap_err()
            .code,
            "invalid_input"
        );
    }

    #[test]
    fn profile_detection_reads_profiles_names_locks_and_fallback_label() {
        let home = temp_home("detect");
        let env = write_browser_fixture(&home, false);
        let browsers = detect_browsers(&env);
        let brave = browsers.iter().find(|b| b.id == "brave").unwrap();
        assert!(brave.installed);
        assert_eq!(brave.family, "brave");
        assert!(brave
            .path
            .as_ref()
            .unwrap()
            .ends_with("bin/brave-browser"));
        assert!(brave.profile_root.is_some());
        assert_eq!(brave.profiles.iter().filter(|p| !p.is_fallback).count(), 2);
        let work = brave.profiles.iter().find(|p| p.id == "Profile 1").unwrap();
        assert_eq!(work.name, "Work");
        assert!(work.is_last_used);
        assert!(work.is_default, "last used profile is the default");
        assert!(!work.locked);
        let personal = brave.profiles.iter().find(|p| p.id == "Default").unwrap();
        assert_eq!(personal.name, "Personal");
        assert!(!personal.is_default);
        let chrome = browsers.iter().find(|b| b.id == "chrome").unwrap();
        assert!(!chrome.installed);
        assert!(chrome.profiles.is_empty());
        let edge = browsers.iter().find(|b| b.id == "edge").unwrap();
        assert!(!edge.installed);

        let home2 = temp_home("locked");
        let env2 = write_browser_fixture(&home2, true);
        let brave2 = detect_browsers(&env2)
            .into_iter()
            .find(|b| b.id == "brave")
            .unwrap();
        let prof2 = brave2.profiles.iter().find(|p| p.id == "Default").unwrap();
        assert!(prof2.locked);
        assert_eq!(prof2.lock_pid, Some(4242));
        assert_eq!(parse_lock_pid("my-host-99"), Some(99));
        assert_eq!(parse_lock_pid("no-digits"), None);

        let root2 = home2.join(".config/BraveSoftware/Brave-Browser");
        let fb_root = fallback_root(&root2);
        std::fs::create_dir_all(fb_root.join("Default")).unwrap();
        let profiles = detect_profiles_in_root(&root2);
        let fb = profiles.iter().find(|p| p.is_fallback).unwrap();
        assert_eq!(fb.id, "Default");
        assert!(fb.name.contains("Fallback"));
        assert!(fb.name.contains("not your real profile"));
        assert!(fb.path.contains("-pilcrow-fallback"));
        assert_eq!(
            profiles.iter().filter(|p| p.is_fallback).count(),
            1,
            "fallback is listed separately, never mixed into real profiles"
        );

        let home3 = temp_home("noname");
        let root3 = home3.join(".config/BraveSoftware/Brave-Browser");
        std::fs::create_dir_all(root3.join("Profile 2")).unwrap();
        let profiles3 = detect_profiles_in_root(&root3);
        assert_eq!(profiles3.len(), 1);
        assert_eq!(profiles3[0].id, "Profile 2");
        assert_eq!(profiles3[0].name, "Profile 2");

        let _ = std::fs::remove_dir_all(&home);
        let _ = std::fs::remove_dir_all(&home2);
        let _ = std::fs::remove_dir_all(&home3);
    }

    #[test]
    fn launch_args_use_real_profile_and_loopback_and_display_modes() {
        let dir = PathBuf::from("/home/k/.config/BraveSoftware/Brave-Browser/Default");
        let headful = launch_args(&dir, "headful", 1280, 720);
        assert!(headful
            .iter()
            .any(|a| a == "--user-data-dir=/home/k/.config/BraveSoftware/Brave-Browser/Default"));
        assert!(headful
            .iter()
            .any(|a| a == "--remote-debugging-address=127.0.0.1"));
        assert!(headful.iter().any(|a| a == "--remote-debugging-port=0"));
        assert!(headful.iter().any(|a| a == "--new-window"));
        assert!(!headful.iter().any(|a| a == "--headless=new"));
        assert!(headful.iter().any(|a| a == "--window-size=1280,720"));

        let headless = launch_args(&dir, "headless", 800, 600);
        assert!(headless.iter().any(|a| a == "--headless=new"));
        assert!(!headless.iter().any(|a| a == "--new-window"));
        assert!(headless.iter().any(|a| a == "--window-size=800,600"));

        assert_eq!(resolve_display(None, true).0, "headful");
        assert_eq!(resolve_display(None, false).0, "headless");
        assert!(resolve_display(None, false).1.unwrap().contains("no display"));
        assert_eq!(resolve_display(Some(true), true).0, "headless");
        assert_eq!(resolve_display(Some(false), true).0, "headful");
        let (d, note) = resolve_display(Some(false), false);
        assert_eq!(d, "headless");
        assert!(note.unwrap().contains("no display"));
    }

    #[test]
    fn cdp_url_must_be_loopback_and_devtools_port_parses() {
        assert_eq!(
            validate_cdp_url("ws://127.0.0.1:9222/devtools/browser/x").unwrap(),
            ("127.0.0.1".to_string(), 9222)
        );
        assert_eq!(
            validate_cdp_url("ws://[::1]:9222/devtools/browser/x").unwrap(),
            ("::1".to_string(), 9222)
        );
        for bad in [
            "ws://192.168.1.50:9222/devtools/browser/x",
            "ws://10.0.0.2:9222/devtools/browser/x",
            "ws://0.0.0.0:9222/devtools/browser/x",
            "ws://example.com:9222/devtools/browser/x",
            "ws://localhost:9222/devtools/browser/x",
            "http://127.0.0.1:9222/json/version",
            "ws://127.0.0.1/devtools/browser/x",
        ] {
            let err = validate_cdp_url(bad).unwrap_err();
            assert!(
                err.code == "cdp_not_local" || err.code == "invalid_request",
                "{bad} -> {err:?}"
            );
        }
        assert_eq!(
            cdp_ws_url_from_port(9333, "/devtools/browser/abc"),
            "ws://127.0.0.1:9333/devtools/browser/abc"
        );
        assert_eq!(
            parse_devtools_active_port("9333\n/devtools/browser/abc\n").unwrap(),
            (9333, "/devtools/browser/abc".to_string())
        );
        assert!(parse_devtools_active_port("").is_err());
        assert!(parse_devtools_active_port("abc\n/devtools/browser/x").is_err());
        assert!(parse_devtools_active_port("9333").is_err());
        assert!(parse_devtools_active_port("9333\nno-slash").is_err());
    }

    #[test]
    fn address_bar_urls_are_normalised_and_limited_to_web_schemes() {
        assert_eq!(
            normalize_url("example.com").unwrap(),
            "https://example.com/"
        );
        assert_eq!(
            normalize_url("  https://example.com/a?b=1 ").unwrap(),
            "https://example.com/a?b=1"
        );
        assert_eq!(normalize_url("about:blank").unwrap(), "about:blank");
        assert_eq!(
            normalize_url("http://localhost:3000/x").unwrap(),
            "http://localhost:3000/x"
        );
        for bad in [
            "",
            "javascript:alert(1)",
            "file:///etc/passwd",
            "chrome://settings",
            "data:text/html,hi",
            "about:version",
        ] {
            let err = normalize_url(bad).unwrap_err();
            assert_eq!(err.code, "invalid_url", "{bad}");
        }
    }

    #[tokio::test]
    async fn process_tree_cleanup_kills_children_and_verifies() {
        let home = temp_home("tree");
        let pidfile = home.join("child.pid");
        let script = format!("sleep 60 & echo $! > '{}'; wait", pidfile.display());
        let mut cmd = tokio::process::Command::new("sh");
        cmd.arg("-c")
            .arg(&script)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        #[cfg(unix)]
        cmd.process_group(0);
        let mut child = cmd.spawn().unwrap();
        let pid = child.id().unwrap();
        for _ in 0..100 {
            if std::fs::read_to_string(&pidfile)
                .map(|s| !s.trim().is_empty())
                .unwrap_or(false)
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let child_pid: u32 = std::fs::read_to_string(&pidfile)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert!(registry::process_exists(pid));
        assert!(registry::process_exists(child_pid));
        assert!(registry::process_tree_alive(pid, Some(pid as i32)));
        let verified = tokio::task::spawn_blocking(move || kill_tree_blocking(pid, None))
            .await
            .unwrap();
        assert!(verified, "whole process tree must be verified gone");
        assert!(!registry::process_exists(pid));
        assert!(!registry::process_exists(child_pid), "child must be killed too");
        let _ = child.wait().await;
        let _ = std::fs::remove_dir_all(&home);
    }

    // ---- fake localhost CDP server ----------------------------------------

    #[derive(Clone)]
    struct FakeNav {
        entries: Vec<(i64, String)>,
        index: i64,
    }

    struct FakeTarget {
        id: String,
        url: String,
        title: String,
        session: String,
    }

    struct FakeState {
        targets: Vec<FakeTarget>,
        active: Option<String>,
        commands: Vec<Value>,
        screencast: HashMap<String, Value>,
        acks: Vec<u64>,
        nav: HashMap<String, FakeNav>,
        next_target: u64,
        next_entry: i64,
        browser_close: bool,
        ws_connections: usize,
    }

    #[derive(Clone)]
    struct FakeCdp {
        port: u16,
        url: String,
        state: Arc<StdMutex<FakeState>>,
        conns: Arc<StdMutex<Vec<mpsc::Sender<Value>>>>,
    }

    impl FakeCdp {
        async fn start() -> FakeCdp {
            let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
                .await
                .unwrap();
            let addr = listener.local_addr().unwrap();
            assert!(addr.ip().is_loopback(), "fake CDP binds loopback only");
            let port = addr.port();
            let url = format!("ws://127.0.0.1:{port}/devtools/browser/fake");
            let mut nav = HashMap::new();
            nav.insert(
                "tab-1".to_string(),
                FakeNav {
                    entries: vec![(1, "about:blank".to_string())],
                    index: 0,
                },
            );
            let state = Arc::new(StdMutex::new(FakeState {
                targets: vec![FakeTarget {
                    id: "tab-1".into(),
                    url: "about:blank".into(),
                    title: "about:blank".into(),
                    session: "sess-tab-1".into(),
                }],
                active: Some("tab-1".into()),
                commands: Vec::new(),
                screencast: HashMap::new(),
                acks: Vec::new(),
                nav,
                next_target: 1,
                next_entry: 1,
                browser_close: false,
                ws_connections: 0,
            }));
            let conns: Arc<StdMutex<Vec<mpsc::Sender<Value>>>> =
                Arc::new(StdMutex::new(Vec::new()));
            let fake = FakeCdp {
                port,
                url,
                state: state.clone(),
                conns: conns.clone(),
            };
            tokio::spawn(async move {
                loop {
                    let Ok((stream, _)) = listener.accept().await else {
                        break;
                    };
                    let st = state.clone();
                    let cs = conns.clone();
                    let fake = FakeCdp {
                        port,
                        url: format!("ws://127.0.0.1:{port}/devtools/browser/fake"),
                        state: st,
                        conns: cs,
                    };
                    tokio::spawn(async move {
                        let mut peek = [0u8; 64];
                        let n = match stream.peek(&mut peek).await {
                            Ok(n) => n,
                            Err(_) => return,
                        };
                        if peek[..n].starts_with(b"GET /json") {
                            // Plain HTTP probe (/json/version).
                            let mut s = stream;
                            let mut buf = Vec::new();
                            let mut tmp = [0u8; 512];
                            loop {
                                let k = match s.read(&mut tmp).await {
                                    Ok(k) => k,
                                    Err(_) => return,
                                };
                                if k == 0 {
                                    break;
                                }
                                buf.extend_from_slice(&tmp[..k]);
                                if buf.windows(4).any(|w| w == b"\r\n\r\n") || buf.len() > 8192
                                {
                                    break;
                                }
                            }
                            let close = fake.state.lock().unwrap().browser_close;
                            let (status, body) = if close {
                                ("503 Service Unavailable", "{\"error\":\"closed\"}".to_string())
                            } else {
                                (
                                    "200 OK",
                                    json!({
                                        "Browser": "FakeBrave/1.0",
                                        "webSocketDebuggerUrl": fake.url,
                                    })
                                    .to_string(),
                                )
                            };
                            let resp = format!(
                                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                                body.len()
                            );
                            let _ = s.write_all(resp.as_bytes()).await;
                            let _ = s.shutdown().await;
                            return;
                        }
                        let Ok(ws) = tokio_tungstenite::accept_async(stream).await else {
                            return;
                        };
                        {
                            let mut guard = fake.state.lock().unwrap();
                            guard.ws_connections += 1;
                            guard.browser_close = false;
                        }
                        let (ev_tx, mut ev_rx) = mpsc::channel::<Value>(64);
                        fake.conns.lock().unwrap().push(ev_tx);
                        let (mut write, mut read) = ws.split();
                        loop {
                            tokio::select! {
                                incoming = read.next() => {
                                    match incoming {
                                        Some(Ok(Message::Text(text))) => {
                                            if let Ok(msg) = serde_json::from_str::<Value>(text.as_str()) {
                                                let (reply, close_after) = fake.handle_command(&msg);
                                                if let Some(reply) = reply {
                                                    let _ = write.send(Message::Text(reply.to_string().into())).await;
                                                }
                                                if close_after {
                                                    let senders: Vec<_> = fake.conns.lock().unwrap().clone();
                                                    for tx in senders {
                                                        let _ = tx.send(json!({"__close": true})).await;
                                                    }
                                                    break;
                                                }
                                            }
                                        }
                                        Some(Ok(Message::Close(_))) | None => break,
                                        Some(Ok(_)) => {}
                                        Some(Err(_)) => break,
                                    }
                                }
                                event = ev_rx.recv() => {
                                    match event {
                                        Some(v) if v.get("__close").is_some() => {
                                            let _ = write.send(Message::Close(None)).await;
                                            break;
                                        }
                                        Some(v) => {
                                            let _ = write.send(Message::Text(v.to_string().into())).await;
                                        }
                                        None => break,
                                    }
                                }
                            }
                        }
                    });
                }
            });
            fake
        }

        fn handle_command(&self, msg: &Value) -> (Option<Value>, bool) {
            let id = msg.get("id").cloned().unwrap_or(Value::Null);
            let method = msg
                .get("method")
                .and_then(|m| m.as_str())
                .unwrap_or("")
                .to_string();
            let params = msg.get("params").cloned().unwrap_or_else(|| json!({}));
            let session = msg
                .get("sessionId")
                .and_then(|s| s.as_str())
                .map(|s| s.to_string());
            let mut st = self.state.lock().unwrap();
            st.commands.push(json!({
                "id": id,
                "method": method,
                "params": params,
                "sessionId": session,
            }));
            let tab_id = session
                .as_deref()
                .and_then(|s| s.strip_prefix("sess-"))
                .unwrap_or("")
                .to_string();
            let outcome: Result<Value, String> = match method.as_str() {
                "Browser.getVersion" => Ok(json!({ "product": "FakeBrave/1.0", "revision": "1" })),
                "Target.setDiscoverTargets" => Ok(json!({})),
                "Target.getTargets" => Ok(json!({
                    "targetInfos": st
                        .targets
                        .iter()
                        .map(|t| json!({
                            "targetId": t.id,
                            "type": "page",
                            "title": t.title,
                            "url": t.url,
                            "attached": false,
                        }))
                        .collect::<Vec<_>>(),
                })),
                "Target.createTarget" => {
                    st.next_target += 1;
                    let target_id = format!("tab-{}", st.next_target);
                    let url = params
                        .get("url")
                        .and_then(|u| u.as_str())
                        .unwrap_or("about:blank")
                        .to_string();
                    st.next_entry += 1;
                    let entry = st.next_entry;
                    st.nav.insert(
                        target_id.clone(),
                        FakeNav {
                            entries: vec![(entry, url.clone())],
                            index: 0,
                        },
                    );
                    st.targets.push(FakeTarget {
                        id: target_id.clone(),
                        url: url.clone(),
                        title: url,
                        session: format!("sess-{target_id}"),
                    });
                    Ok(json!({ "targetId": target_id }))
                }
                "Target.attachToTarget" => {
                    let tid = params
                        .get("targetId")
                        .and_then(|t| t.as_str())
                        .unwrap_or("");
                    match st.targets.iter().find(|t| t.id == tid) {
                        Some(t) => Ok(json!({ "sessionId": t.session })),
                        None => Err("No target with given id".to_string()),
                    }
                }
                "Target.activateTarget" => {
                    if let Some(tid) = params.get("targetId").and_then(|t| t.as_str()) {
                        st.active = Some(tid.to_string());
                    }
                    Ok(json!({}))
                }
                "Target.closeTarget" => {
                    let tid = params
                        .get("targetId")
                        .and_then(|t| t.as_str())
                        .unwrap_or("")
                        .to_string();
                    st.targets.retain(|t| t.id != tid);
                    st.nav.remove(&tid);
                    if st.active.as_deref() == Some(tid.as_str()) {
                        st.active = st.targets.first().map(|t| t.id.clone());
                    }
                    Ok(json!({ "success": true }))
                }
                "Page.startScreencast" => {
                    st.screencast
                        .insert(session.clone().unwrap_or_else(|| "default".into()), params.clone());
                    Ok(json!({}))
                }
                "Page.stopScreencast" => {
                    let key = session.clone().unwrap_or_else(|| "default".into());
                    st.screencast.remove(&key);
                    Ok(json!({}))
                }
                "Page.navigate" => {
                    let url = params
                        .get("url")
                        .and_then(|u| u.as_str())
                        .unwrap_or("")
                        .to_string();
                    if url.contains("fail") {
                        Ok(json!({ "errorText": "net::ERR_FAILED" }))
                    } else {
                        st.next_entry += 1;
                        let entry = st.next_entry;
                        let nav = st.nav.entry(tab_id.clone()).or_insert_with(|| FakeNav {
                            entries: vec![(0, "about:blank".into())],
                            index: 0,
                        });
                        nav.entries.truncate((nav.index + 1) as usize);
                        nav.entries.push((entry, url.clone()));
                        nav.index = (nav.entries.len() - 1) as i64;
                        if let Some(t) = st.targets.iter_mut().find(|t| t.id == tab_id) {
                            t.url = url.clone();
                            t.title = url;
                        }
                        Ok(json!({ "frameId": "frame-1" }))
                    }
                }
                "Page.getNavigationHistory" => {
                    let nav = st.nav.get(&tab_id).cloned().unwrap_or(FakeNav {
                        entries: Vec::new(),
                        index: 0,
                    });
                    Ok(json!({
                        "currentIndex": nav.index,
                        "entries": nav
                            .entries
                            .iter()
                            .map(|(id, url)| json!({ "id": id, "url": url, "title": url }))
                            .collect::<Vec<_>>(),
                    }))
                }
                "Page.navigateToHistoryEntry" => {
                    let entry_id = params.get("entryId").and_then(|e| e.as_i64()).unwrap_or(0);
                    let mut updated = None;
                    if let Some(nav) = st.nav.get_mut(&tab_id) {
                        if let Some(pos) = nav.entries.iter().position(|(id, _)| *id == entry_id) {
                            nav.index = pos as i64;
                            updated = Some(nav.entries[pos].1.clone());
                        }
                    }
                    if let (Some(url), Some(t)) =
                        (updated, st.targets.iter_mut().find(|t| t.id == tab_id))
                    {
                        t.url = url;
                    }
                    Ok(json!({}))
                }
                "Page.reload" | "Page.bringToFront" => Ok(json!({})),
                "Page.captureScreenshot" => Ok(json!({
                    "data": "ZmFrZS1qcGVnLWJ5dGVz"
                })),
                "Input.dispatchMouseEvent"
                | "Input.dispatchTouchEvent"
                | "Input.insertText"
                | "Input.dispatchKeyEvent" => Ok(json!({})),
                "Runtime.evaluate" => {
                    Ok(json!({ "result": { "type": "number", "value": 1 } }))
                }
                "Page.screencastFrameAck" => {
                    if let Some(sid) = params.get("sessionId").and_then(|v| v.as_u64()) {
                        st.acks.push(sid);
                    }
                    Ok(json!({}))
                }
                "Browser.close" => {
                    st.browser_close = true;
                    Ok(json!({}))
                }
                other => Err(format!("unknown method {other}")),
            };
            match outcome {
                Ok(result) => {
                    let close_after = method == "Browser.close";
                    (
                        Some(json!({ "id": id, "result": result })),
                        close_after,
                    )
                }
                Err(message) => (
                    Some(json!({ "id": id, "error": { "code": -32000, "message": message } })),
                    false,
                ),
            }
        }

        fn commands(&self, method: &str) -> Vec<Value> {
            self.state
                .lock()
                .unwrap()
                .commands
                .iter()
                .filter(|c| c.get("method").and_then(|m| m.as_str()) == Some(method))
                .cloned()
                .collect()
        }

        async fn send_frame(
            &self,
            target_session: &str,
            jpeg: &[u8],
            ack_id: u64,
            width: u32,
            height: u32,
        ) {
            let data = base64::engine::general_purpose::STANDARD.encode(jpeg);
            let event = json!({
                "method": "Page.screencastFrame",
                "sessionId": target_session,
                "params": {
                    "data": data,
                    "metadata": {
                        "deviceWidth": width,
                        "deviceHeight": height,
                        "pageScaleFactor": 1,
                        "offsetTop": 0,
                        "scrollOffsetX": 0,
                        "scrollOffsetY": 0,
                    },
                    "sessionId": ack_id,
                },
            });
            let senders: Vec<_> = self.conns.lock().unwrap().clone();
            for tx in senders {
                let _ = tx.send(event.clone()).await;
            }
        }

        async fn close_connections(&self) {
            let senders: Vec<_> = self.conns.lock().unwrap().clone();
            for tx in senders {
                let _ = tx.send(json!({ "__close": true })).await;
            }
        }

        fn acks(&self) -> Vec<u64> {
            self.state.lock().unwrap().acks.clone()
        }
    }

    fn test_launcher(
        cdp_port: u16,
        calls: Arc<AtomicU64>,
        specs: Arc<StdMutex<Vec<LaunchSpec>>>,
    ) -> Launcher {
        Arc::new(move |spec: &LaunchSpec| {
            calls.fetch_add(1, Ordering::SeqCst);
            specs.lock().unwrap().push(spec.clone());
            std::fs::create_dir_all(&spec.user_data_dir).ok();
            std::fs::write(
                spec.user_data_dir.join("DevToolsActivePort"),
                format!("{cdp_port}\n/devtools/browser/fake\n"),
            )
            .map_err(|e| BrowserError::new("launch_failed", format!("write DevToolsActivePort: {e}")))?;
            let mut cmd = tokio::process::Command::new("sh");
            cmd.arg("-c")
                .arg("sleep 60")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            #[cfg(unix)]
            cmd.process_group(0);
            cmd.spawn()
                .map_err(|e| BrowserError::new("launch_failed", format!("spawn fake browser: {e}")))
        })
    }

    fn launch_req(browser_id: &str, profile_id: Option<&str>, allow_fallback: bool) -> LaunchRequest {
        LaunchRequest {
            browser_id: browser_id.to_string(),
            profile_id: profile_id.map(str::to_string),
            allow_fallback,
            headless: None,
            window_width: None,
            window_height: None,
        }
    }

    #[tokio::test]
    async fn locked_profile_attaches_or_uses_explicit_labelled_fallback() {
        // Part 1: locked, no CDP, fallback not allowed -> honest error, no process.
        let home = temp_home("lockedpolicy");
        let env = write_browser_fixture(&home, true);
        let calls = Arc::new(AtomicU64::new(0));
        let specs = Arc::new(StdMutex::new(Vec::new()));
        let fake = FakeCdp::start().await;
        let service = BrowserService::for_tests(
            env.clone(),
            Some(test_launcher(fake.port, calls.clone(), specs.clone())),
            vec![],
        );
        let err = service
            .launch(launch_req("brave", Some("Default"), false))
            .await
            .unwrap_err();
        assert_eq!(err.code, "profile_locked");
        assert!(err.message.contains("allow_fallback"));
        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "no process starts when fallback is not allowed"
        );
        assert_eq!(service.status().await.state, "idle");

        // Part 2: locked, no CDP, allow_fallback=true -> labelled fallback profile.
        let res = service
            .launch(LaunchRequest {
                browser_id: "brave".into(),
                profile_id: Some("Default".into()),
                allow_fallback: true,
                headless: None,
                window_width: Some(1024),
                window_height: Some(640),
            })
            .await
            .unwrap();
        assert_eq!(res.state, "running");
        assert_eq!(res.profile_mode, "fallback");
        assert_eq!(res.profile_id.as_deref(), Some("Default"));
        assert_eq!(res.requested_profile_id.as_deref(), Some("Default"));
        assert!(res.profile_locked);
        assert!(res
            .profile_path
            .as_deref()
            .unwrap()
            .contains("-pilcrow-fallback"));
        let note = res.profile_note.as_ref().unwrap();
        assert!(note.contains("FALLBACK"), "{note}");
        assert!(note.contains("not signed in"), "{note}");
        assert_eq!(res.display, "headless", "no DISPLAY in the test env");
        assert!(res.display_note.as_deref().unwrap().contains("no display"));
        assert!(!res.audio);
        assert_eq!(res.cdp.as_ref().unwrap().host, "127.0.0.1");
        assert!(res.cdp.as_ref().unwrap().loopback_only);

        let specs_now = specs.lock().unwrap().clone();
        assert_eq!(specs_now.len(), 1);
        assert!(specs_now[0]
            .args
            .iter()
            .any(|a| a == "--remote-debugging-address=127.0.0.1"));
        assert!(specs_now[0]
            .args
            .iter()
            .any(|a| a == "--remote-debugging-port=0"));
        let fallback_arg = format!(
            "--user-data-dir={}",
            fallback_root(&home.join(".config/BraveSoftware/Brave-Browser")).display()
        );
        assert!(specs_now[0].args.iter().any(|a| a == &fallback_arg));
        let real_arg = format!(
            "--user-data-dir={}",
            home.join(".config/BraveSoftware/Brave-Browser").display()
        );
        assert!(
            !specs_now[0].args.iter().any(|a| a == &real_arg),
            "fallback launch never opens the locked real profile directory"
        );
        assert_eq!(
            service.status().await.profile_mode,
            "fallback",
            "fallback label stays visible in status"
        );
        let close = service.close().await.unwrap();
        assert!(close.closed && close.verified);
        assert_eq!(close.mode, "launched");
        assert_eq!(service.status().await.state, "idle");
        let _ = std::fs::remove_dir_all(&home);

        // Part 3: locked profile + reachable localhost CDP -> attach real profile, no launch.
        let home2 = temp_home("lockedattach");
        let env2 = write_browser_fixture(&home2, true);
        let calls2 = Arc::new(AtomicU64::new(0));
        let specs2 = Arc::new(StdMutex::new(Vec::new()));
        let fake2 = FakeCdp::start().await;
        let service2 = BrowserService::for_tests(
            env2.clone(),
            Some(test_launcher(fake2.port, calls2.clone(), specs2.clone())),
            vec![fake2.port],
        );
        let res2 = service2
            .launch(launch_req("brave", Some("Default"), false))
            .await
            .unwrap();
        assert_eq!(res2.state, "attached");
        assert!(res2.attached);
        assert_eq!(res2.profile_mode, "real");
        assert!(res2.profile_locked);
        assert_eq!(res2.profile_id.as_deref(), Some("Default"));
        assert!(res2.profile_note.as_deref().unwrap().contains("locked"));
        assert!(res2
            .browser_name
            .as_deref()
            .unwrap()
            .contains("Brave"));
        assert_eq!(
            calls2.load(Ordering::SeqCst),
            0,
            "attach must not launch a new browser"
        );
        let close2 = service2.close().await.unwrap();
        assert_eq!(close2.mode, "attached");
        assert!(close2.verified);
        let _ = std::fs::remove_dir_all(&home2);
    }

    #[tokio::test]
    async fn cdp_session_lifecycle_tabs_navigation_input_screencast_and_close() {
        let home = temp_home("lifecycle");
        let env = write_browser_fixture(&home, false);
        let fake = FakeCdp::start().await;
        let calls = Arc::new(AtomicU64::new(0));
        let specs = Arc::new(StdMutex::new(Vec::new()));
        let service = BrowserService::for_tests(
            env.clone(),
            Some(test_launcher(fake.port, calls.clone(), specs.clone())),
            vec![fake.port],
        );
        let mut events = service.subscribe_events();

        let launched = service
            .launch(LaunchRequest {
                browser_id: "brave".into(),
                profile_id: None,
                allow_fallback: false,
                headless: None,
                window_width: Some(1280),
                window_height: Some(720),
            })
            .await
            .unwrap();
        assert_eq!(launched.state, "running");
        assert_eq!(launched.profile_mode, "real");
        assert_eq!(
            launched.profile_id.as_deref(),
            Some("Profile 1"),
            "last used real profile selected by default"
        );
        assert_eq!(
            launched.profile_path.as_deref().unwrap(),
            home.join(".config/BraveSoftware/Brave-Browser/Profile 1")
                .to_string_lossy()
        );
        assert!(!launched.profile_locked);
        assert_eq!(launched.display, "headless");
        assert!(!launched.audio);
        let pid = launched.pid.unwrap();
        assert!(registry::process_exists(pid));
        let launcher_spec = specs.lock().unwrap()[0].clone();
        let real_dir = home.join(".config/BraveSoftware/Brave-Browser");
        assert!(launcher_spec
            .args
            .iter()
            .any(|a| a == &format!("--user-data-dir={}", real_dir.display())));
        assert!(launcher_spec
            .args
            .iter()
            .any(|a| a == "--remote-debugging-address=127.0.0.1"));
        assert_eq!(launched.cdp.as_ref().unwrap().host, "127.0.0.1");
        assert_eq!(launched.cdp.as_ref().unwrap().port, fake.port);

        // Tabs: list, open, switch.
        let tabs = service.tabs("list", None, None).await.unwrap();
        assert_eq!(tabs.tabs.len(), 1);
        assert_eq!(tabs.tabs[0].tab_id, "tab-1");
        assert_eq!(tabs.active_tab_id.as_deref(), Some("tab-1"));
        let opened = service
            .tabs("open", None, Some("example.com/new".into()))
            .await
            .unwrap();
        assert_eq!(opened.tabs.len(), 2);
        assert_eq!(opened.active_tab_id.as_deref(), Some("tab-2"));
        assert_eq!(
            fake.commands("Target.createTarget")[0]["params"]["url"],
            "https://example.com/new"
        );
        let switched = service
            .tabs("switch", Some("tab-1".into()), None)
            .await
            .unwrap();
        assert_eq!(switched.active_tab_id.as_deref(), Some("tab-1"));
        assert!(fake
            .commands("Target.activateTarget")
            .iter()
            .any(|c| c["params"]["targetId"] == "tab-1"));

        // Navigation: goto -> back -> no_history -> reload; bad URLs fail honestly.
        let nav = service
            .navigate(None, "goto", Some("example.com/page".into()))
            .await
            .unwrap();
        assert_eq!(nav.action, "goto");
        assert_eq!(nav.url, "https://example.com/page");
        assert_eq!(nav.tab_id, "tab-1");
        assert!(fake.commands("Page.navigate").iter().any(|c| {
            c["params"]["url"] == "https://example.com/page"
                && c["sessionId"] == "sess-tab-1"
        }));
        let back = service.navigate(None, "back", None).await.unwrap();
        assert_eq!(back.action, "back");
        assert_eq!(back.url, "about:blank");
        assert!(!back.can_go_back);
        assert!(back.can_go_forward);
        assert!(!fake.commands("Page.navigateToHistoryEntry").is_empty());
        let no_back = service.navigate(None, "back", None).await.unwrap_err();
        assert_eq!(no_back.code, "no_history");
        let reload = service.navigate(None, "reload", None).await.unwrap();
        assert_eq!(reload.action, "reload");
        assert!(!fake.commands("Page.reload").is_empty());
        let bad_nav = service
            .navigate(None, "goto", Some("javascript:alert(1)".into()))
            .await
            .unwrap_err();
        assert_eq!(bad_nav.code, "invalid_url");
        let fail_nav = service
            .navigate(None, "goto", Some("https://fail.example".into()))
            .await
            .unwrap_err();
        assert_eq!(fail_nav.code, "navigation_failed");

        // Input through the CDP Input domain on the active tab session.
        service
            .input(
                None,
                BrowserInputEvent::Click {
                    x: 11.0,
                    y: 22.0,
                    button: None,
                    click_count: None,
                    modifiers: vec![],
                },
            )
            .await
            .unwrap();
        service
            .input(
                Some("tab-1".into()),
                BrowserInputEvent::Type {
                    text: "hello".into(),
                },
            )
            .await
            .unwrap();
        service
            .input(
                None,
                BrowserInputEvent::Key {
                    key: "Enter".into(),
                    modifiers: vec![],
                },
            )
            .await
            .unwrap();
        service
            .input(
                None,
                BrowserInputEvent::Scroll {
                    x: 0.0,
                    y: 0.0,
                    delta_x: 0.0,
                    delta_y: 200.0,
                    modifiers: vec![],
                },
            )
            .await
            .unwrap();
        service
            .input(
                None,
                BrowserInputEvent::Touch {
                    phase: "start".into(),
                    points: vec![BrowserTouchPoint {
                        x: 1.0,
                        y: 2.0,
                        id: None,
                    }],
                    modifiers: vec![],
                },
            )
            .await
            .unwrap();
        assert!(fake.commands("Input.dispatchMouseEvent").iter().any(|c| {
            c["params"]["type"] == "mousePressed"
                && c["params"]["x"] == 11.0
                && c["sessionId"] == "sess-tab-1"
        }));
        assert!(fake
            .commands("Input.insertText")
            .iter()
            .any(|c| c["params"]["text"] == "hello"));
        let key_cmds = fake.commands("Input.dispatchKeyEvent");
        assert_eq!(key_cmds.len(), 2, "keyDown + keyUp");
        assert_eq!(key_cmds[0]["params"]["key"], "Enter");
        assert!(fake
            .commands("Input.dispatchTouchEvent")
            .iter()
            .any(|c| c["params"]["type"] == "touchStart"));
        // Screenshot: CDP Page.captureScreenshot on the active tab session.
        let shot = service.screenshot(None).await.unwrap();
        assert_eq!(shot.tab_id, "tab-1");
        assert_eq!(shot.format, "jpeg");
        assert_eq!(shot.data_b64, "ZmFrZS1qcGVnLWJ5dGVz");
        assert!(fake.commands("Page.captureScreenshot").iter().any(|c| {
            c["params"]["format"] == "jpeg" && c["sessionId"] == "sess-tab-1"
        }));
        assert_eq!(
            service.screenshot(Some("tab-404".into())).await.unwrap_err().code,
            "tab_not_found"
        );
        let bad_input = service
            .input(
                None,
                BrowserInputEvent::Key {
                    key: "NotAKey".into(),
                    modifiers: vec![],
                },
            )
            .await
            .unwrap_err();
        assert_eq!(bad_input.code, "invalid_input");

        // Quality modes change Page.startScreencast params.
        let q = service.set_quality("smooth", None).await.unwrap();
        assert_eq!(q.preset, "smooth");
        assert_eq!(q.quality, PRESET_SMOOTH);
        assert!(service.start_screencast().await.unwrap());
        assert!(service.status().await.screencast);
        let sc = fake.commands("Page.startScreencast");
        assert_eq!(sc.last().unwrap()["params"]["quality"], 55);
        assert_eq!(sc.last().unwrap()["params"]["maxWidth"], 1280);
        let q_sharp = service.set_quality("sharp", None).await.unwrap();
        assert_eq!(q_sharp.quality, PRESET_SHARP);
        let sc = fake.commands("Page.startScreencast");
        assert_eq!(sc.last().unwrap()["params"]["quality"], 90);
        assert!(sc.last().unwrap()["params"].get("maxWidth").is_none());
        let q_auto = service.set_quality("auto", None).await.unwrap();
        assert!(q_auto.auto);
        assert_eq!(q_auto.preset, "sharp", "auto starts from the current preset");
        let err_q = service.set_quality("ultra", None).await.unwrap_err();
        assert_eq!(err_q.code, "invalid_request");

        // Screencast frame drop policy: a burst is throttled to one latest frame;
        // every frame is still acked so the browser keeps streaming.
        service.set_quality("sharp", None).await.unwrap(); // 10fps = 100ms
        let slot = service.frame_slot();
        slot.clear();
        let offered_before = slot.offered();
        let jpeg = b"\xff\xd8frame\xff\xd9";
        for i in 0..5u8 {
            let mut payload = jpeg.to_vec();
            payload.push(i);
            fake.send_frame("sess-tab-1", &payload, 1000 + i as u64, 1920, 1080)
                .await;
        }
        for _ in 0..200 {
            if fake.acks().len() >= 5 && !slot.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let mut acks = fake.acks();
        acks.sort_unstable();
        assert_eq!(
            acks,
            vec![1000, 1001, 1002, 1003, 1004],
            "every frame is acked even when dropped"
        );
        assert_eq!(
            slot.offered() - offered_before,
            1,
            "burst throttled to one published frame, dropped not buffered"
        );
        let frame = slot.take().expect("one latest frame");
        assert_eq!(frame.width, 1920);
        assert_eq!(frame.height, 1080);
        assert_eq!(frame.data.last().copied(), Some(0));
        assert!(frame.data.starts_with(b"\xff\xd8"));
        assert!(slot.take().is_none(), "nothing buffered beyond the single slot");

        // After the throttle window a new frame is accepted and replaces the slot.
        tokio::time::sleep(Duration::from_millis(120)).await;
        let mut payload = jpeg.to_vec();
        payload.push(9);
        fake.send_frame("sess-tab-1", &payload, 1005, 1920, 1080)
            .await;
        let mut got = None;
        for _ in 0..200 {
            if let Some(f) = slot.take() {
                got = Some(f);
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let got = got.expect("frame after interval accepted");
        assert_eq!(got.data.last().copied(), Some(9));
        assert!(fake.acks().contains(&1005));

        // Panel disconnect semantics: stopping the screencast keeps browser + tabs.
        let stopped = service.stop_screencast().await;
        assert!(!stopped);
        assert!(!fake.commands("Page.stopScreencast").is_empty());
        let after_disconnect = service.status().await;
        assert_eq!(after_disconnect.state, "running");
        assert!(!after_disconnect.screencast);
        assert_eq!(after_disconnect.tabs.len(), 2, "tabs survive relay stop");
        // Reattach relay: screencast starts again, tabs intact, no new launch.
        assert!(service.start_screencast().await.unwrap());
        assert_eq!(service.status().await.tabs.len(), 2);
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // Close a tab.
        let closed_tab = service
            .tabs("close", Some("tab-2".into()), None)
            .await
            .unwrap();
        assert_eq!(closed_tab.tabs.len(), 1);
        assert_eq!(closed_tab.active_tab_id.as_deref(), Some("tab-1"));

        // Explicit close ends the browser and its whole process tree.
        let close = service.close().await.unwrap();
        assert!(close.closed && close.verified);
        assert_eq!(close.mode, "launched");
        assert_eq!(close.pid, Some(pid));
        assert!(!registry::process_exists(pid), "browser process tree must be gone");
        let idle = service.status().await;
        assert_eq!(idle.state, "idle");
        assert!(idle.tabs.is_empty());
        let again = service.close().await.unwrap_err();
        assert_eq!(again.code, "not_running");
        while let Ok(ev) = events.try_recv() {
            assert!(
                !matches!(ev, BrowserServiceEvent::Crashed { .. }),
                "explicit close must not report a crash"
            );
        }
        let _ = std::fs::remove_dir_all(&home);
    }

    #[tokio::test]
    async fn crash_is_reported_and_relaunch_recovers_tabs_and_process() {
        let home = temp_home("crash");
        let env = write_browser_fixture(&home, false);
        let fake = FakeCdp::start().await;
        let calls = Arc::new(AtomicU64::new(0));
        let specs = Arc::new(StdMutex::new(Vec::new()));
        let service = BrowserService::for_tests(
            env.clone(),
            Some(test_launcher(fake.port, calls.clone(), specs.clone())),
            vec![fake.port],
        );
        let mut events = service.subscribe_events();
        let launched = service
            .launch(launch_req("brave", Some("Default"), false))
            .await
            .unwrap();
        let pid = launched.pid.unwrap();
        service
            .tabs("open", None, Some("https://example.com/keep".into()))
            .await
            .unwrap();

        // Crash the browser process behind the node's back.
        let killed =
            tokio::task::spawn_blocking(move || kill_tree_blocking(pid, None))
                .await
                .unwrap();
        assert!(killed);
        let event = tokio::time::timeout(Duration::from_secs(5), events.recv())
            .await
            .expect("crash event")
            .unwrap();
        match event {
            BrowserServiceEvent::Crashed {
                reason,
                exit_code,
                message,
            } => {
                assert_eq!(reason, "browser_exited");
                assert!(message.contains("exited unexpectedly"));
                let _ = exit_code; // signal-terminated processes have no numeric exit code
            }
            other => panic!("unexpected event: {other:?}"),
        }
        let crashed = service.status().await;
        assert_eq!(crashed.state, "crashed");
        assert_eq!(crashed.crashed_reason.as_deref(), Some("browser_exited"));
        assert!(crashed.crashed_message.is_some());
        assert!(crashed.crashed_at_ms.is_some());
        assert_eq!(crashed.tabs.len(), 2, "last tabs kept for the crashed state");
        assert!(!crashed.screencast);

        // Relaunch: same config, new process, running again.
        let relaunched = service.relaunch().await.unwrap();
        assert_eq!(relaunched.state, "running");
        assert_eq!(relaunched.crashed_reason, None);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        let pid2 = relaunched.pid.unwrap();
        assert!(registry::process_exists(pid2));
        assert!(!service.tabs("list", None, None).await.unwrap().tabs.is_empty());

        // Losing CDP while the process lives is also a crash state (honest reason).
        fake.close_connections().await;
        let mut saw = None;
        for _ in 0..300 {
            if let Ok(ev) = events.try_recv() {
                if matches!(ev, BrowserServiceEvent::Crashed { .. }) {
                    saw = Some(ev);
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let saw = saw.expect("cdp disconnect crash event");
        match saw {
            BrowserServiceEvent::Crashed { reason, .. } => assert_eq!(reason, "cdp_disconnected"),
            other => panic!("{other:?}"),
        }
        let crashed2 = service.status().await;
        assert_eq!(crashed2.state, "crashed");
        assert_eq!(crashed2.crashed_reason.as_deref(), Some("cdp_disconnected"));

        // Relaunch after CDP loss cleans the old live process tree first.
        let relaunched2 = service.relaunch().await.unwrap();
        assert!(!registry::process_exists(pid2), "old tree cleaned before relaunch");
        assert_eq!(relaunched2.state, "running");
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        let close = service.close().await.unwrap();
        assert!(close.verified);
        let _ = std::fs::remove_dir_all(&home);
    }
}


use serde::de::DeserializeOwned;
use serde::Deserialize;
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize)]
pub struct UmbrielWindow {
    pub id: String,
    #[serde(default)]
    pub app_id: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub workspace: String,
    #[serde(default)]
    pub output: String,
    #[serde(default)]
    pub active: bool,
    #[serde(default)]
    pub focused: bool,
    #[serde(default)]
    pub visible: bool,
    #[serde(default)]
    pub floating: bool,
    #[serde(default)]
    pub minimized: bool,
    #[serde(default)]
    pub scratchpad: String,
    #[serde(default)]
    pub column: i32,
    #[serde(default)]
    pub row: i32,
    #[serde(default)]
    pub w: i32,
    #[serde(default)]
    pub h: i32,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize)]
pub struct UmbrielWorkspace {
    pub id: String,
    #[serde(default)]
    pub index: i32,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub output: String,
    #[serde(default)]
    pub active: bool,
    #[serde(default)]
    pub focused: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub struct UmbrielOutput {
    pub name: String,
    #[serde(default)]
    pub focused: bool,
    #[serde(default)]
    pub active: bool,
    #[serde(default)]
    pub scale: f64,
    #[serde(default)]
    pub usable_area: Option<UsableArea>,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize)]
pub struct UsableArea {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum SocketReply<T> {
    Ok { ok: T },
    Err { err: String },
}

fn resolve_socket_path() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("UMBRIEL_SOCKET") {
        let pb = PathBuf::from(p);
        if pb.exists() {
            return Some(pb);
        }
    }
    let runtime_dir = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from)?;
    if let Some(wl) = std::env::var_os("WAYLAND_DISPLAY") {
        let candidate = runtime_dir.join(format!("umbriel-{}.sock", wl.to_string_lossy()));
        if candidate.exists() {
            return Some(candidate);
        }
    }
    let rd = std::fs::read_dir(&runtime_dir).ok()?;
    for entry in rd.flatten() {
        let name = entry.file_name();
        let s = name.to_string_lossy();
        if s.starts_with("umbriel-") && s.ends_with(".sock") {
            return Some(entry.path());
        }
    }
    None
}

fn socket_call<T: DeserializeOwned>(payload: &str) -> Result<T, String> {
    let path = resolve_socket_path().ok_or_else(|| "UMBRIEL_SOCKET not found".to_string())?;
    let mut stream = UnixStream::connect(&path)
        .map_err(|e| format!("failed to connect to {}: {e}", path.display()))?;
    let timeout = Some(Duration::from_millis(400));
    let _ = stream.set_read_timeout(timeout);
    let _ = stream.set_write_timeout(timeout);

    stream
        .write_all(payload.as_bytes())
        .and_then(|_| stream.write_all(b"\n"))
        .and_then(|_| stream.flush())
        .map_err(|e| format!("socket write failed: {e}"))?;

    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader
        .read_line(&mut line)
        .map_err(|e| format!("socket read failed: {e}"))?;

    match serde_json::from_str::<SocketReply<T>>(&line)
        .map_err(|e| format!("failed to parse socket reply: {e}"))?
    {
        SocketReply::Ok { ok } => Ok(ok),
        SocketReply::Err { err } => Err(err),
    }
}

pub fn fetch_windows() -> Result<Vec<UmbrielWindow>, String> {
    if let Ok(wins) = socket_call::<Vec<UmbrielWindow>>(r#"{"cmd":"windows"}"#) {
        return Ok(wins);
    }
    let out = Command::new("umbriel")
        .args(["windows", "--json"])
        .output()
        .map_err(|e| format!("failed to run `umbriel windows --json`: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "`umbriel windows --json` exited with {}: {}",
            out.status,
            String::from_utf8_lossy(&out.stderr)
        ));
    }
    serde_json::from_slice(&out.stdout)
        .map_err(|e| format!("failed to parse windows JSON: {e}"))
}

pub fn fetch_workspaces() -> Result<Vec<UmbrielWorkspace>, String> {
    if let Ok(ws) = socket_call::<Vec<UmbrielWorkspace>>(r#"{"cmd":"workspaces"}"#) {
        return Ok(ws);
    }
    let out = Command::new("umbriel")
        .args(["workspaces", "--json"])
        .output()
        .map_err(|e| format!("failed to run `umbriel workspaces --json`: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "`umbriel workspaces --json` exited with {}",
            out.status
        ));
    }
    serde_json::from_slice(&out.stdout)
        .map_err(|e| format!("failed to parse workspaces JSON: {e}"))
}

pub fn fetch_outputs() -> Result<Vec<UmbrielOutput>, String> {
    if let Ok(outs) = socket_call::<Vec<UmbrielOutput>>(r#"{"cmd":"outputs"}"#) {
        return Ok(outs);
    }
    let out = Command::new("umbriel")
        .args(["outputs", "--json"])
        .output()
        .map_err(|e| format!("failed to run `umbriel outputs --json`: {e}"))?;
    if !out.status.success() {
        return Err(format!("`umbriel outputs --json` exited with {}", out.status));
    }
    serde_json::from_slice(&out.stdout)
        .map_err(|e| format!("failed to parse outputs JSON: {e}"))
}

pub fn focus_window(window_id: &str) -> Result<(), String> {
    let payload = serde_json::json!({
        "cmd": "action",
        "action": "window-focus",
        "window": window_id,
    })
    .to_string();
    if socket_call::<serde_json::Value>(&payload).is_ok() {
        return Ok(());
    }
    let status = Command::new("umbriel")
        .args(["msg", "window-focus", window_id])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|e| format!("failed to run `umbriel msg window-focus`: {e}"))?;
    if !status.success() {
        return Err(format!("`umbriel msg window-focus` exited with {status}"));
    }
    Ok(())
}

pub fn run_action(action: &str) {
    let payload = serde_json::json!({
        "cmd": "action",
        "action": action,
    })
    .to_string();
    if socket_call::<serde_json::Value>(&payload).is_ok() {
        return;
    }
    let _ = Command::new("umbriel")
        .args(["msg", action])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

static SUBMAP_ACTIVE: AtomicBool = AtomicBool::new(false);

pub fn enter_submap(name: &str) {
    if name.is_empty() {
        return;
    }
    let payload = serde_json::json!({
        "cmd": "action",
        "action": "submap",
        "submap": name,
    })
    .to_string();
    let ok = socket_call::<serde_json::Value>(&payload).is_ok()
        || Command::new("umbriel")
            .args(["msg", "submap", name])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
    if ok {
        SUBMAP_ACTIVE.store(true, Ordering::SeqCst);
    }
}

pub fn reset_submap() {
    if SUBMAP_ACTIVE.swap(false, Ordering::SeqCst) {
        if socket_call::<serde_json::Value>(
            r#"{"cmd":"action","action":"submap","submap":"reset"}"#,
        )
        .is_err()
        {
            let _ = Command::new("umbriel")
                .args(["msg", "submap", "reset"])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
    }
}

pub fn force_reset_submap() {
    SUBMAP_ACTIVE.store(false, Ordering::SeqCst);
    if socket_call::<serde_json::Value>(r#"{"cmd":"action","action":"submap","submap":"reset"}"#)
        .is_err()
    {
        let _ = Command::new("umbriel")
            .args(["msg", "submap", "reset"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

/// Tracks most-recently-active window timestamps by subscribing to `umbriel subscribe windows`.
#[derive(Clone)]
pub struct MruTracker {
    map: Arc<Mutex<HashMap<String, Instant>>>,
}

impl MruTracker {
    pub fn spawn() -> Self {
        let map = Arc::new(Mutex::new(HashMap::new()));
        let bg = Arc::clone(&map);

        // Seed with current active window
        if let Ok(wins) = fetch_windows() {
            let now = Instant::now();
            if let Ok(mut guard) = bg.lock() {
                for w in wins {
                    if w.active {
                        guard.insert(w.id, now);
                    }
                }
            }
        }

        thread::Builder::new()
            .name("umbriel-mru".into())
            .spawn(move || loop {
                let mut child = match Command::new("umbriel")
                    .args(["subscribe", "windows"])
                    .stdout(Stdio::piped())
                    .stderr(Stdio::null())
                    .spawn()
                {
                    Ok(c) => c,
                    Err(_) => {
                        thread::sleep(std::time::Duration::from_secs(2));
                        continue;
                    }
                };

                if let Some(stdout) = child.stdout.take() {
                    let reader = BufReader::new(stdout);
                    for line in reader.lines().map_while(Result::ok) {
                        if let Ok(val) = serde_json::from_str::<serde_json::Value>(&line) {
                            record_active_from_event(&val, &bg);
                        }
                    }
                }
                let _ = child.wait();
                thread::sleep(std::time::Duration::from_secs(1));
            })
            .ok();

        Self { map }
    }

    pub fn last_active(&self, id: &str) -> Option<Instant> {
        self.map.lock().ok().and_then(|m| m.get(id).copied())
    }
}

fn record_active_from_event(val: &serde_json::Value, map: &Arc<Mutex<HashMap<String, Instant>>>) {
    let now = Instant::now();
    // Handle either an array of windows or an object containing a windows array or active window id.
    let windows = val
        .as_array()
        .or_else(|| val.get("windows").and_then(|v| v.as_array()))
        .or_else(|| val.get("data").and_then(|v| v.as_array()));

    if let Some(arr) = windows {
        if let Ok(mut guard) = map.lock() {
            for item in arr {
                if item.get("active").and_then(|v| v.as_bool()) == Some(true) {
                    if let Some(id) = item.get("id").and_then(|v| v.as_str()) {
                        guard.insert(id.to_string(), now);
                    }
                }
            }
        }
        return;
    }

    if val.get("active").and_then(|v| v.as_bool()) == Some(true) {
        if let Some(id) = val.get("id").and_then(|v| v.as_str()) {
            if let Ok(mut guard) = map.lock() {
                guard.insert(id.to_string(), now);
            }
        }
    }
}

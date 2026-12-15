//! Desktop screen metadata (`hyprctl`) and on-demand PNG capture (`grim` / `wl-paste`), off the GTK main thread.
//! Gives Ghost ambient awareness of what app/window is open behind the bar without introducing any new tool:
//! window titles and geometry go as untrusted `<screen>` metadata (~40 tokens, zero pixels), while explicit
//! capture (`Alt+S` or button) or on-demand `grim` via existing `bash` + `read_file` handles visual questions.

use std::process::Command;

use omui::gtk::gio;
use serde_json::Value;

/// Window metadata captured from Hyprland behind Ghost's layer-shell overlay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScreenSnapshot {
    /// Formatted lines to send in `POST /api/messages` `screen` (no outer `<screen>` tags).
    pub context: String,
    /// `grim -g` geometry of the focused window (`"x,y WxH"`), if any.
    pub capture_geom: Option<String>,
    /// Active monitor name (`"eDP-1"`), fallback when no window geometry is available.
    pub capture_monitor: Option<String>,
    /// Short human label for the attached screenshot chip (e.g. `"Telegram"` or `"Screen"`).
    pub active_label: String,
}

fn clean_title(raw: &str, max_chars: usize) -> String {
    let flat: String = raw.chars().filter(|&c| !c.is_control() && !matches!(c, '\u{200e}' | '\u{200f}' | '\u{2066}'..='\u{2069}')).collect();
    let collapsed = flat.split_whitespace().collect::<Vec<_>>().join(" ");
    let count = collapsed.chars().count();
    if count <= max_chars {
        collapsed
    } else {
        let mut s: String = collapsed.chars().take(max_chars.saturating_sub(1)).collect();
        s.push('…');
        s
    }
}

fn geom_of(win: &Value) -> Option<String> {
    let at = win.get("at")?.as_array()?;
    let size = win.get("size")?.as_array()?;
    let (x, y) = (at.first()?.as_i64()?, at.get(1)?.as_i64()?);
    let (w, h) = (size.first()?.as_i64()?, size.get(1)?.as_i64()?);
    (w > 0 && h > 0).then(|| format!("{x},{y} {w}x{h}"))
}

fn friendly_app_name(class: &str) -> String {
    let trimmed = class.trim();
    if trimmed.is_empty() {
        return "Window".to_string();
    }
    let last = trimmed.rsplit('.').find(|seg| !seg.eq_ignore_ascii_case("desktop") && !seg.is_empty()).unwrap_or(trimmed);
    let mut chars = last.chars();
    match chars.next() {
        Some(first) => format!("{}{}", first.to_uppercase(), chars.as_str()),
        None => "Window".to_string(),
    }
}

fn is_ghost_window(win: &Value) -> bool {
    let class = win["class"].as_str().unwrap_or("");
    let title = win["title"].as_str().unwrap_or("");
    class.eq_ignore_ascii_case("io.github.ferdousbhai.ghost") || (class.eq_ignore_ascii_case("ghost-bar") && title == "Ghost")
}

/// Build a compact, prompt-injection-safe screen summary from `hyprctl` JSON payloads.
pub fn snapshot_from_json(active: &Value, workspace: &Value, clients: &Value, has_grim: bool) -> Option<ScreenSnapshot> {
    let ws_id = workspace["id"].as_i64().or_else(|| active["workspace"]["id"].as_i64());
    let ws_name = workspace["name"].as_str().or_else(|| active["workspace"]["name"].as_str()).unwrap_or("");
    let monitor = workspace["monitor"].as_str().filter(|s| !s.is_empty()).map(str::to_string);

    let active_valid = active.is_object() && !active["address"].as_str().unwrap_or("").is_empty() && !is_ghost_window(active);

    let mut lines = Vec::new();
    let mut capture_geom = None;
    let mut active_label = "Screen".to_string();
    let active_addr = active["address"].as_str().unwrap_or("");

    if active_valid {
        let class = clean_title(active["class"].as_str().unwrap_or(""), 48);
        let title = clean_title(active["title"].as_str().unwrap_or(""), 100);
        let geom = geom_of(active);
        active_label = friendly_app_name(&class);
        let mut meta = Vec::new();
        if let Some(g) = &geom {
            meta.push(format!("geom {g}"));
        }
        if let Some(m) = &monitor {
            meta.push(format!("monitor {m}"));
        }
        if !ws_name.is_empty() {
            meta.push(format!("workspace {ws_name}"));
        }
        let meta_str = if meta.is_empty() { String::new() } else { format!(" ({})", meta.join(", ")) };
        lines.push(format!("focused: {class} — \"{title}\"{meta_str}"));
        capture_geom = geom;
    } else if let Some(m) = &monitor {
        lines.push(format!("monitor: {m} (workspace {ws_name}, no focused window)"));
    }

    if let Some(list) = clients.as_array() {
        let mut others = Vec::new();
        for win in list {
            if is_ghost_window(win) || win["mapped"] != Value::Bool(true) || win["hidden"] == Value::Bool(true) {
                continue;
            }
            if !active_addr.is_empty() && win["address"].as_str() == Some(active_addr) {
                continue;
            }
            if let Some(id) = ws_id
                && win["workspace"]["id"].as_i64() != Some(id)
            {
                continue;
            }
            let class = clean_title(win["class"].as_str().unwrap_or(""), 40);
            let title = clean_title(win["title"].as_str().unwrap_or(""), 80);
            if class.is_empty() && title.is_empty() {
                continue;
            }
            let g = geom_of(win).map(|g| format!(" ({g})")).unwrap_or_default();
            others.push(format!("{class} — \"{title}\"{g}"));
            if others.len() >= 6 {
                break;
            }
        }
        if !others.is_empty() {
            lines.push(format!("also visible: {}", others.join("; ")));
        }
    }

    if lines.is_empty() {
        return None;
    }
    if has_grim {
        let cmd = match (&capture_geom, &monitor) {
            (Some(g), _) => format!("grim -g '{g}' /tmp/ghost-screen.png"),
            (None, Some(m)) => format!("grim -o '{m}' /tmp/ghost-screen.png"),
            (None, None) => "grim /tmp/ghost-screen.png".to_string(),
        };
        lines.push(format!(
            "If the owner asks about something visual on screen and attached no screenshot, capture it via bash with `{cmd}`, inspect with read_file, then remove the temp file."
        ));
    }
    Some(ScreenSnapshot { context: lines.join("\n"), capture_geom, capture_monitor: monitor, active_label })
}

fn on_path(bin: &str) -> bool {
    std::env::var_os("PATH").is_some_and(|paths| std::env::split_paths(&paths).any(|dir| dir.join(bin).is_file()))
}

pub fn grim_installed() -> bool {
    static GRIM: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *GRIM.get_or_init(|| on_path("grim"))
}

fn hyprctl_installed() -> bool {
    static HYPRCTL: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *HYPRCTL.get_or_init(|| on_path("hyprctl"))
}

fn hypr_socket_path() -> Option<std::path::PathBuf> {
    let sig = std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE").filter(|s| !s.is_empty())?;
    let runtime = std::env::var_os("XDG_RUNTIME_DIR").filter(|s| !s.is_empty())?;
    let path = std::path::PathBuf::from(runtime).join("hypr").join(sig).join(".socket.sock");
    path.exists().then_some(path)
}

fn hypr_ipc_json(socket: &std::path::Path, subcmd: &str) -> Option<Value> {
    use std::io::{Read, Write};
    use std::os::unix::net::UnixStream;
    let mut stream = UnixStream::connect(socket).ok()?;
    let _ = stream.set_read_timeout(Some(std::time::Duration::from_millis(250)));
    let _ = stream.set_write_timeout(Some(std::time::Duration::from_millis(250)));
    stream.write_all(format!("j/{subcmd}").as_bytes()).ok()?;
    let mut out = Vec::with_capacity(4096);
    stream.read_to_end(&mut out).ok()?;
    serde_json::from_slice(&out).ok()
}

fn hyprctl_json(socket: Option<&std::path::Path>, subcmd: &str) -> Value {
    if let Some(sock) = socket
        && let Some(val) = hypr_ipc_json(sock, subcmd)
    {
        return val;
    }
    if !hyprctl_installed() {
        return Value::Null;
    }
    Command::new("hyprctl")
        .args([subcmd, "-j"])
        .output()
        .ok()
        .filter(|out| out.status.success())
        .and_then(|out| serde_json::from_slice(&out.stdout).ok())
        .unwrap_or(Value::Null)
}

/// Snapshot Hyprland's focused window and visible workspace windows off the GTK main thread.
pub async fn snapshot() -> Option<ScreenSnapshot> {
    std::env::var_os("HYPRLAND_INSTANCE_SIGNATURE")?;
    let has_grim = grim_installed();
    gio::spawn_blocking(move || {
        let socket = hypr_socket_path();
        if socket.is_none() && !hyprctl_installed() {
            return None;
        }
        let active = hyprctl_json(socket.as_deref(), "activewindow");
        let workspace = hyprctl_json(socket.as_deref(), "activeworkspace");
        let clients = hyprctl_json(socket.as_deref(), "clients");
        snapshot_from_json(&active, &workspace, &clients, has_grim)
    })
    .await
    .ok()
    .flatten()
}

/// Capture the focused window (or active monitor fallback) as PNG bytes via `grim` off the GTK main thread.
pub async fn capture_window(geom: Option<String>, monitor: Option<String>) -> Result<Vec<u8>, String> {
    gio::spawn_blocking(move || {
        let mut cmd = Command::new("grim");
        if let Some(g) = geom.as_deref().filter(|s| !s.is_empty()) {
            cmd.args(["-g", g]);
        } else if let Some(m) = monitor.as_deref().filter(|s| !s.is_empty()) {
            cmd.args(["-o", m]);
        }
        cmd.arg("-");
        let out = cmd.output().map_err(|err| format!("Could not run grim: {err}"))?;
        if !out.status.success() {
            let msg = String::from_utf8_lossy(&out.stderr).trim().to_string();
            return Err(if msg.is_empty() { "Screenshot capture failed.".to_string() } else { msg });
        }
        if out.stdout.is_empty() {
            return Err("Screenshot capture returned no image.".to_string());
        }
        Ok(out.stdout)
    })
    .await
    .map_err(|_| "Screenshot capture was cancelled.".to_string())?
}

/// Fallback clipboard image reader via `wl-paste` for Wayland sessions where GTK's `wl_data_offer`
/// has not yet synchronized right after summoning a layer-shell surface.
pub async fn clipboard_image_via_wl_paste() -> Option<(String, Vec<u8>)> {
    if !on_path("wl-paste") {
        return None;
    }
    gio::spawn_blocking(|| {
        let listed = Command::new("wl-paste").arg("--list-types").output().ok()?;
        if !listed.status.success() {
            return None;
        }
        let types: Vec<&str> = std::str::from_utf8(&listed.stdout).ok()?.lines().map(str::trim).collect();
        let wanted = ["image/png", "image/jpeg", "image/webp", "image/gif"].into_iter().find(|m| types.contains(m))?;
        let data = Command::new("wl-paste").args(["--no-newline", "--type", wanted]).output().ok()?;
        if !data.status.success() || data.stdout.is_empty() {
            return None;
        }
        Some((wanted.to_string(), data.stdout))
    })
    .await
    .ok()
    .flatten()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn builds_compact_snapshot_strips_bidi_and_lists_same_workspace_siblings() {
        let active = json!({
            "address": "0x1",
            "class": "org.telegram.desktop",
            "title": "\u{200e}\u{2066}Singularity\u{2069}",
            "at": [12, 44],
            "size": [1704, 1061],
            "workspace": { "id": 14, "name": "14" }
        });
        let workspace = json!({ "id": 14, "name": "14", "monitor": "eDP-1" });
        let clients = json!([
            active.clone(),
            { "address": "0x2", "class": "chromium", "title": "PR #42 - GitHub", "at": [1720, 44], "size": [1700, 1061], "mapped": true, "hidden": false, "workspace": { "id": 14 } },
            { "address": "0x3", "class": "Alacritty", "title": "other ws", "at": [0, 0], "size": [800, 600], "mapped": true, "hidden": false, "workspace": { "id": 2 } },
            { "address": "0x4", "class": "io.github.ferdousbhai.Ghost", "title": "Ghost", "at": [0, 0], "size": [760, 200], "mapped": true, "hidden": false, "workspace": { "id": 14 } }
        ]);
        let snap = snapshot_from_json(&active, &workspace, &clients, true).expect("snapshot");
        assert_eq!(snap.active_label, "Telegram");
        assert_eq!(snap.capture_geom.as_deref(), Some("12,44 1704x1061"));
        assert!(snap.context.contains("focused: org.telegram.desktop — \"Singularity\" (geom 12,44 1704x1061, monitor eDP-1, workspace 14)"));
        assert!(snap.context.contains("also visible: chromium — \"PR #42 - GitHub\" (1720,44 1700x1061)"));
        assert!(!snap.context.contains("other ws"));
        assert!(!snap.context.contains("Ghost"));
        assert!(snap.context.contains("grim -g '12,44 1704x1061' /tmp/ghost-screen.png"));
    }
}

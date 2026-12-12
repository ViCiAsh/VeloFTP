//! Lightweight, zero-dependency Discord Rich Presence client over Windows Named Pipes
//! (`\\.\pipe\discord-ipc-0` .. `9`). Gracefully no-ops if Discord is not running.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

const DEFAULT_CLIENT_ID: &str = "1581292633865584807";

#[derive(Clone)]
pub struct DiscordRpc {
    enabled: Arc<AtomicBool>,
    #[cfg(target_os = "windows")]
    pipe: Arc<Mutex<Option<std::fs::File>>>,
}

impl Default for DiscordRpc {
    fn default() -> Self {
        Self::new(false)
    }
}

impl DiscordRpc {
    pub fn new(enabled: bool) -> Self {
        Self {
            enabled: Arc::new(AtomicBool::new(enabled)),
            #[cfg(target_os = "windows")]
            pipe: Arc::new(Mutex::new(None)),
        }
    }

    pub fn set_enabled(&self, enabled: bool) {
        let prev = self.enabled.swap(enabled, Ordering::Relaxed);
        if prev && !enabled {
            self.clear_activity();
        }
    }

    pub fn set_watching(
        &self,
        title: &str,
        state_line: &str,
        position_secs: f64,
        duration_secs: f64,
        speed: f64,
    ) {
        if !self.enabled.load(Ordering::Relaxed) {
            return;
        }
        let title_owned = title.to_string();
        let state_owned = state_line.to_string();
        let this = self.clone();
        std::thread::spawn(move || {
            this.send_activity(Some((
                &title_owned,
                &state_owned,
                position_secs,
                duration_secs,
                speed,
            )));
        });
    }

    pub fn clear_activity(&self) {
        let this = self.clone();
        std::thread::spawn(move || {
            this.send_activity(None);
        });
    }

    #[cfg(target_os = "windows")]
    fn send_activity(&self, activity: Option<(&str, &str, f64, f64, f64)>) {
        use std::io::{Read, Write};

        let mut guard = self.pipe.lock().unwrap_or_else(|e| e.into_inner());
        if guard.is_none() {
            if activity.is_none() {
                return;
            }
            // Try connecting to discord-ipc-0..9
            for idx in 0..10 {
                let path = format!(r"\\.\pipe\discord-ipc-{idx}");
                if let Ok(mut file) = std::fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open(&path)
                {
                    let hs = serde_json::json!({
                        "v": 1,
                        "client_id": DEFAULT_CLIENT_ID
                    })
                    .to_string();
                    if write_ipc_frame(&mut file, 0, hs.as_bytes()).is_ok() {
                        // Drain handshake response header+payload (best-effort)
                        let mut hdr = [0u8; 8];
                        if file.read_exact(&mut hdr).is_ok() {
                            let len = u32::from_le_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]) as usize;
                            if len <= 65536 {
                                let mut sink = vec![0u8; len];
                                let _ = file.read_exact(&mut sink);
                            }
                        }
                        *guard = Some(file);
                        break;
                    }
                }
            }
        }

        let Some(file) = guard.as_mut() else {
            return;
        };

        let pid = std::process::id();
        let nonce = format!("veloftp-{}", std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0));

        let payload = if let Some((details, state_line, pos_secs, dur_secs, speed)) = activity {
            let now_ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as i64)
                .unwrap_or(0);
            let eff_speed = speed.clamp(0.25, 4.0);
            let elapsed_ms = ((pos_secs.max(0.0) / eff_speed) * 1000.0).round() as i64;
            let start_ms = (now_ms - elapsed_ms).max(0);
            let timestamps = if dur_secs > 1.0 {
                let remaining_ms =
                    (((dur_secs - pos_secs).max(0.0) / eff_speed) * 1000.0).round() as i64;
                serde_json::json!({
                    "start": start_ms,
                    "end": now_ms + remaining_ms
                })
            } else {
                serde_json::json!({
                    "start": start_ms
                })
            };
            serde_json::json!({
                "cmd": "SET_ACTIVITY",
                "args": {
                    "pid": pid,
                    "activity": {
                        "details": details,
                        "state": state_line,
                        "type": 3,
                        "timestamps": timestamps,
                        "assets": {
                            "large_image": "veloftp_logo",
                            "large_text": "Streaming VeloFTP"
                        }
                    }
                },
                "nonce": nonce
            })
        } else {
            serde_json::json!({
                "cmd": "SET_ACTIVITY",
                "args": {
                    "pid": pid
                },
                "nonce": nonce
            })
        };

        let payload_str = payload.to_string();
        if write_ipc_frame(file, 1, payload_str.as_bytes()).is_err() {
            // Pipe broke (e.g. Discord restarted); reconnect once if setting an active status
            *guard = None;
            if activity.is_some() {
                for idx in 0..10 {
                    let path = format!(r"\\.\pipe\discord-ipc-{idx}");
                    if let Ok(mut fresh) = std::fs::OpenOptions::new()
                        .read(true)
                        .write(true)
                        .open(&path)
                    {
                        let hs = serde_json::json!({ "v": 1, "client_id": DEFAULT_CLIENT_ID })
                            .to_string();
                        if write_ipc_frame(&mut fresh, 0, hs.as_bytes()).is_ok() {
                            let mut hdr = [0u8; 8];
                            if fresh.read_exact(&mut hdr).is_ok() {
                                let len =
                                    u32::from_le_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]) as usize;
                                if len <= 65536 {
                                    let mut sink = vec![0u8; len];
                                    let _ = fresh.read_exact(&mut sink);
                                }
                            }
                            if write_ipc_frame(&mut fresh, 1, payload_str.as_bytes()).is_ok() {
                                let _ = fresh.flush();
                                *guard = Some(fresh);
                            }
                            break;
                        }
                    }
                }
            }
            return;
        }
        let _ = file.flush();

        // Drain SET_ACTIVITY response so the Discord IPC pipe stays healthy
        let mut hdr = [0u8; 8];
        if file.read_exact(&mut hdr).is_ok() {
            let len = u32::from_le_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]) as usize;
            if len <= 65536 {
                let mut resp_buf = vec![0u8; len];
                if file.read_exact(&mut resp_buf).is_ok() {
                    if let Ok(txt) = std::str::from_utf8(&resp_buf) {
                        if txt.contains("\"evt\":\"ERROR\"") {
                            tracing::warn!("Discord RPC error: {txt}");
                            *guard = None;
                        }
                    }
                }
            }
        }
    }

    #[cfg(not(target_os = "windows"))]
    fn send_activity(&self, _activity: Option<(&str, &str, f64, f64, f64)>) {}
}

#[cfg(target_os = "windows")]
fn write_ipc_frame(file: &mut std::fs::File, opcode: u32, payload: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut header = [0u8; 8];
    header[0..4].copy_from_slice(&opcode.to_le_bytes());
    header[4..8].copy_from_slice(&(payload.len() as u32).to_le_bytes());
    file.write_all(&header)?;
    file.write_all(payload)?;
    Ok(())
}

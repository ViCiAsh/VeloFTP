use crate::models::CustomPlayer;
use anyhow::{anyhow, Context, Result};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Command;

#[cfg(target_os = "windows")]
use std::os::windows::process::CommandExt;

#[derive(Debug, Clone)]
pub struct VideoAppInfo {
    pub name: String,
    pub path: String,
    pub is_windows_default: bool,
    pub supports_http_stream: bool,
    pub is_custom: bool,
}

pub struct DetectedPlayer {
    pub name: String,
    pub path: PathBuf,
}

pub fn discover_video_apps(custom_players: &[CustomPlayer]) -> Vec<VideoAppInfo> {
    let mut apps: Vec<VideoAppInfo> = Vec::new();
    let mut seen_paths: HashSet<String> = HashSet::new();

    let default_info = detect_windows_default_video_app();

    // 1. Add Windows default first if found
    if let Some((def_name, def_path, supports)) = &default_info {
        let key = def_path.to_lowercase();
        if !key.is_empty() {
            seen_paths.insert(key);
        }
        apps.push(VideoAppInfo {
            name: def_name.clone(),
            path: def_path.clone(),
            is_windows_default: true,
            supports_http_stream: *supports,
            is_custom: false,
        });
    }

    // 2. Custom user-added players
    for cp in custom_players {
        let p = Path::new(&cp.path);
        if p.exists() {
            let key = cp.path.to_lowercase();
            if seen_paths.insert(key) {
                apps.push(VideoAppInfo {
                    name: cp.name.clone(),
                    path: cp.path.clone(),
                    is_windows_default: false,
                    supports_http_stream: true,
                    is_custom: true,
                });
            }
        }
    }

    // 3. Known Windows video players
    for (display_name, exe_names, extra_paths) in known_players() {
        let mut found_path: Option<PathBuf> = None;

        for exe in exe_names {
            if let Some(p) = find_in_path(exe) {
                found_path = Some(p);
                break;
            }
            if let Some(p) = query_app_paths(exe) {
                found_path = Some(p);
                break;
            }
        }

        if found_path.is_none() {
            for candidate in extra_paths {
                if candidate.is_file() {
                    found_path = Some(candidate);
                    break;
                }
            }
        }

        if let Some(p) = found_path {
            let p_str = p.to_string_lossy().to_string();
            let key = p_str.to_lowercase();
            if seen_paths.insert(key) {
                apps.push(VideoAppInfo {
                    name: display_name.to_string(),
                    path: p_str,
                    is_windows_default: false,
                    supports_http_stream: true,
                    is_custom: false,
                });
            }
        }
    }

    apps
}

pub fn find_supported_windows_default(custom_players: &[CustomPlayer]) -> Option<VideoAppInfo> {
    discover_video_apps(custom_players)
        .into_iter()
        .find(|a| a.is_windows_default && a.supports_http_stream && !a.path.is_empty())
}

pub fn detect_player(configured_path: &str) -> Option<DetectedPlayer> {
    let trimmed = configured_path.trim();
    if !trimmed.is_empty() {
        let p = PathBuf::from(trimmed);
        if p.exists() {
            let name = p
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("Player")
                .to_string();
            return Some(DetectedPlayer { name, path: p });
        }
    }

    if let Some(def) = find_supported_windows_default(&[]) {
        return Some(DetectedPlayer {
            name: def.name,
            path: PathBuf::from(def.path),
        });
    }

    for app in discover_video_apps(&[]) {
        if app.supports_http_stream && !app.path.is_empty() {
            return Some(DetectedPlayer {
                name: app.name,
                path: PathBuf::from(app.path),
            });
        }
    }

    None
}

pub fn launch_with_path(exe_path: &str, stream_url: &str, title: &str) -> Result<String> {
    let p = Path::new(exe_path);
    if !p.exists() {
        return Err(anyhow!("Player executable not found: {exe_path}"));
    }

    let name = p
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("Player")
        .to_string();

    let mut cmd = Command::new(p);
    if is_named(p, "mpv") {
        cmd.arg(format!("--force-media-title={title}"))
            .arg(stream_url);
    } else if is_named(p, "ffplay") {
        cmd.args(["-window_title", title, stream_url]);
    } else {
        cmd.arg(stream_url);
    }

    cmd.spawn()
        .with_context(|| format!("Failed to launch {}", p.display()))?;

    Ok(name)
}

pub fn launch_external_player(
    configured_path: &str,
    stream_url: &str,
    title: &str,
) -> Result<String> {
    let player = detect_player(configured_path).ok_or_else(|| {
        anyhow!("No video player found. Install VLC/MPV or add a custom player.")
    })?;
    launch_with_path(&player.path.to_string_lossy(), stream_url, title)
}

fn known_players() -> Vec<(&'static str, Vec<&'static str>, Vec<PathBuf>)> {
    let local = dirs::data_local_dir();
    let home = dirs::home_dir();

    let mut mpv_paths = vec![
        PathBuf::from(r"C:\Program Files\mpv\mpv.exe"),
        PathBuf::from(r"C:\Program Files (x86)\mpv\mpv.exe"),
    ];
    if let Some(ref l) = local {
        mpv_paths.push(l.join(r"Programs\mpv\mpv.exe"));
    }
    if let Some(ref h) = home {
        mpv_paths.push(h.join(r"scoop\shims\mpv.exe"));
    }

    let mut vlc_paths = vec![
        PathBuf::from(r"C:\Program Files\VideoLAN\VLC\vlc.exe"),
        PathBuf::from(r"C:\Program Files (x86)\VideoLAN\VLC\vlc.exe"),
    ];
    if let Some(ref h) = home {
        vlc_paths.push(h.join(r"scoop\shims\vlc.exe"));
    }

    vec![
        ("VLC media player", vec!["vlc"], vlc_paths),
        ("mpv", vec!["mpv"], mpv_paths),
        (
            "PotPlayer",
            vec!["PotPlayerMini64", "PotPlayerMini"],
            vec![
                PathBuf::from(r"C:\Program Files\DAUM\PotPlayer\PotPlayerMini64.exe"),
                PathBuf::from(r"C:\Program Files (x86)\DAUM\PotPlayer\PotPlayerMini.exe"),
            ],
        ),
        (
            "MPC-HC",
            vec!["mpc-hc64", "mpc-hc"],
            vec![
                PathBuf::from(r"C:\Program Files\MPC-HC\mpc-hc64.exe"),
                PathBuf::from(r"C:\Program Files (x86)\MPC-HC\mpc-hc.exe"),
                PathBuf::from(r"C:\Program Files (x86)\K-Lite Codec Pack\MPC-HC64\mpc-hc64.exe"),
            ],
        ),
        (
            "MPC-BE",
            vec!["mpc-be64", "mpc-be"],
            vec![
                PathBuf::from(r"C:\Program Files\MPC-BE x64\mpc-be64.exe"),
                PathBuf::from(r"C:\Program Files\MPC-BE\mpc-be.exe"),
            ],
        ),
        (
            "SMPlayer",
            vec!["smplayer"],
            vec![
                PathBuf::from(r"C:\Program Files\SMPlayer\smplayer.exe"),
                PathBuf::from(r"C:\Program Files (x86)\SMPlayer\smplayer.exe"),
            ],
        ),
        (
            "KMPlayer",
            vec!["KMPlayer64", "KMPlayer"],
            vec![
                PathBuf::from(r"C:\Program Files\KMPlayer 64X\KMPlayer64.exe"),
                PathBuf::from(r"C:\KMPlayer\KMPlayer.exe"),
            ],
        ),
        (
            "Kodi",
            vec!["kodi"],
            vec![PathBuf::from(r"C:\Program Files\Kodi\kodi.exe")],
        ),
        ("FFplay", vec!["ffplay"], vec![]),
        (
            "Windows Media Player (Legacy)",
            vec!["wmplayer"],
            vec![
                PathBuf::from(r"C:\Program Files\Windows Media Player\wmplayer.exe"),
                PathBuf::from(r"C:\Program Files (x86)\Windows Media Player\wmplayer.exe"),
            ],
        ),
    ]
}

fn find_in_path(bin: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    let exe_name = if cfg!(windows) && !bin.ends_with(".exe") {
        format!("{bin}.exe")
    } else {
        bin.to_string()
    };

    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(&exe_name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn query_app_paths(_bin: &str) -> Option<PathBuf> {
    #[cfg(target_os = "windows")]
    {
        let exe = if _bin.ends_with(".exe") {
            _bin.to_string()
        } else {
            format!("{_bin}.exe")
        };
        for hive in [
            format!(r"HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\App Paths\{exe}"),
            format!(r"HKCU\SOFTWARE\Microsoft\Windows\CurrentVersion\App Paths\{exe}"),
        ] {
            if let Some(val) = reg_query_default(&hive) {
                let cleaned = val.trim_matches('"').trim();
                let p = PathBuf::from(cleaned);
                if p.is_file() {
                    return Some(p);
                }
            }
        }
    }
    None
}

fn detect_windows_default_video_app() -> Option<(String, String, bool)> {
    #[cfg(not(target_os = "windows"))]
    {
        return None;
    }

    #[cfg(target_os = "windows")]
    {
        for ext in [".mp4", ".mkv"] {
            let key = format!(
                r"HKCU\Software\Microsoft\Windows\CurrentVersion\Explorer\FileExts\{ext}\UserChoice"
            );
            let Some(prog_id) = reg_query_value(&key, "ProgId") else {
                continue;
            };

            if prog_id.contains("ZuneVideo") || prog_id.contains("AppX") {
                return Some((
                    "Windows Media Player / Movies & TV (UWP)".to_string(),
                    String::new(),
                    false,
                ));
            }

            let cmd_key = format!(r"HKCR\{prog_id}\shell\open\command");
            if let Some(raw_cmd) = reg_query_default(&cmd_key) {
                if let Some(exe) = extract_exe_from_command(&raw_cmd) {
                    if Path::new(&exe).is_file() {
                        let friendly = friendly_name_for_exe(&exe);
                        let supports = !exe.to_lowercase().contains("windowsvideo");
                        return Some((friendly, exe, supports));
                    }
                }
            }
        }
        None
    }
}

#[cfg(target_os = "windows")]
fn reg_query_default(key: &str) -> Option<String> {
    let mut cmd = Command::new("reg");
    cmd.creation_flags(0x0800_0000);
    let out = cmd.args(["query", key, "/ve"]).output().ok()?;
    if !out.status.success() {
        return None;
    }
    parse_reg_output(&String::from_utf8_lossy(&out.stdout))
}

#[cfg(target_os = "windows")]
fn reg_query_value(key: &str, value_name: &str) -> Option<String> {
    let mut cmd = Command::new("reg");
    cmd.creation_flags(0x0800_0000);
    let out = cmd.args(["query", key, "/v", value_name]).output().ok()?;
    if !out.status.success() {
        return None;
    }
    parse_reg_output(&String::from_utf8_lossy(&out.stdout))
}

#[cfg(target_os = "windows")]
fn parse_reg_output(stdout: &str) -> Option<String> {
    for line in stdout.lines() {
        if let Some(idx) = line.find("REG_SZ").or_else(|| line.find("REG_EXPAND_SZ")) {
            let after = &line[idx..];
            let mut parts = after.splitn(2, char::is_whitespace);
            let _type = parts.next()?;
            let val = parts.next()?.trim();
            if !val.is_empty() {
                return Some(expand_env_vars(val));
            }
        }
    }
    None
}

#[cfg(target_os = "windows")]
fn expand_env_vars(s: &str) -> String {
    let mut out = s.to_string();
    for (var, val) in std::env::vars() {
        let token = format!("%{var}%");
        if out.to_ascii_lowercase().contains(&token.to_ascii_lowercase()) {
            // Case-insensitive replace
            let lower = out.to_ascii_lowercase();
            let tok_lower = token.to_ascii_lowercase();
            if let Some(pos) = lower.find(&tok_lower) {
                out.replace_range(pos..pos + tok_lower.len(), &val);
            }
        }
    }
    out
}

#[cfg(target_os = "windows")]
fn extract_exe_from_command(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if let Some(rest) = trimmed.strip_prefix('"') {
        let end = rest.find('"')?;
        return Some(rest[..end].to_string());
    }
    // Handle unquoted paths with spaces like: C:\Program Files\VideoLAN\VLC\vlc.exe %1
    let low = trimmed.to_ascii_lowercase();
    if let Some(idx) = low.find(".exe") {
        let candidate = trimmed[..idx + 4].trim();
        if !candidate.is_empty() {
            return Some(candidate.to_string());
        }
    }
    trimmed.split_whitespace().next().map(|s| s.to_string())
}

#[cfg(target_os = "windows")]
fn friendly_name_for_exe(exe: &str) -> String {
    let stem = Path::new(exe)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("Default Player");
    match stem.to_ascii_lowercase().as_str() {
        "vlc" => "VLC media player".to_string(),
        "mpv" => "mpv".to_string(),
        "potplayermini64" | "potplayermini" => "PotPlayer".to_string(),
        "mpc-hc64" | "mpc-hc" => "MPC-HC".to_string(),
        "mpc-be64" | "mpc-be" => "MPC-BE".to_string(),
        "wmplayer" => "Windows Media Player (Legacy)".to_string(),
        "smplayer" => "SMPlayer".to_string(),
        _ => stem.to_string(),
    }
}

fn is_named(path: &Path, expected: &str) -> bool {
    path.file_stem()
        .and_then(|s| s.to_str())
        .map(|s| s.eq_ignore_ascii_case(expected))
        .unwrap_or(false)
}

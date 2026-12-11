use anyhow::{anyhow, Context, Result};
use std::path::{Path, PathBuf};
use std::process::Command;

pub struct DetectedPlayer {
    pub name: String,
    pub path: PathBuf,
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

    // Check PATH first (prefer MPV, then VLC, then ffplay)
    for exe in ["mpv", "vlc", "ffplay"] {
        if let Some(found) = find_in_path(exe) {
            return Some(DetectedPlayer {
                name: exe.to_uppercase(),
                path: found,
            });
        }
    }

    // Common Windows installation paths
    #[cfg(target_os = "windows")]
    {
        let mut candidates: Vec<(&str, PathBuf)> = vec![
            ("MPV", PathBuf::from(r"C:\Program Files\mpv\mpv.exe")),
            ("MPV", PathBuf::from(r"C:\Program Files (x86)\mpv\mpv.exe")),
            ("VLC", PathBuf::from(r"C:\Program Files\VideoLAN\VLC\vlc.exe")),
            (
                "VLC",
                PathBuf::from(r"C:\Program Files (x86)\VideoLAN\VLC\vlc.exe"),
            ),
        ];

        if let Some(local) = dirs::data_local_dir() {
            candidates.push(("MPV", local.join(r"Programs\mpv\mpv.exe")));
        }
        if let Some(home) = dirs::home_dir() {
            candidates.push(("MPV", home.join(r"scoop\shims\mpv.exe")));
            candidates.push(("VLC", home.join(r"scoop\shims\vlc.exe")));
        }

        for (name, path) in candidates {
            if path.exists() {
                return Some(DetectedPlayer {
                    name: name.to_string(),
                    path,
                });
            }
        }
    }

    None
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

pub fn launch_external_player(
    configured_path: &str,
    stream_url: &str,
    title: &str,
) -> Result<String> {
    let player = detect_player(configured_path).ok_or_else(|| {
        anyhow!("No video player found. Install MPV or VLC, or set the player executable path in Settings.")
    })?;

    let mut cmd = Command::new(&player.path);
    let is_mpv = is_named(&player.path, "mpv");
    if is_mpv {
        cmd.arg(format!("--force-media-title={title}"))
            .arg(stream_url);
    } else {
        cmd.arg(stream_url);
    }

    cmd.spawn()
        .with_context(|| format!("Failed to launch {}", player.path.display()))?;

    Ok(player.name)
}

fn is_named(path: &Path, expected: &str) -> bool {
    path.file_stem()
        .and_then(|s| s.to_str())
        .map(|s| s.eq_ignore_ascii_case(expected))
        .unwrap_or(false)
}

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ServerKind {
    Ftp,
    HttpIndex,
}

impl ServerKind {
    pub fn label(self) -> &'static str {
        match self {
            ServerKind::Ftp => "FTP",
            ServerKind::HttpIndex => "HTTP Index",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServerConfig {
    pub id: String,
    pub name: String,
    pub kind: ServerKind,
    /// For FTP: hostname or IP. For HTTP Index: base URL (e.g. http://172.16.50.4/movies/)
    pub host_or_url: String,
    pub port: Option<u16>,
    pub username: Option<String>,
    pub password: Option<String>,
    /// Starting directory path (e.g. "/" for FTP, or "" / "/Movies" for HTTP)
    pub root_path: String,
    pub enabled: bool,
    pub last_indexed_ts: Option<i64>,
    pub item_count: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MediaKind {
    Movie,
    Episode,
    Other,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MediaItem {
    pub id: String,
    pub server_id: String,
    pub server_name: String,
    pub remote_path: String,
    pub file_name: String,
    pub size_bytes: u64,
    pub extension: String,
    pub kind: MediaKind,
    pub title: String,
    pub year: Option<u16>,
    pub season: Option<u16>,
    pub episode: Option<u16>,
    pub quality: Option<String>,
    pub tmdb_key: Option<String>,
    pub added_ts: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TmdbMetadata {
    pub key: String,
    pub tmdb_id: u64,
    pub media_type: String,
    pub title: String,
    pub overview: String,
    pub release_year: Option<String>,
    pub rating: Option<f32>,
    pub genres: Vec<String>,
    pub poster_local_path: Option<String>,
    pub backdrop_local_path: Option<String>,
    pub fetched_ts: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WatchHistoryEntry {
    pub media_id: String,
    pub title: String,
    pub subtitle: String,
    pub watched_ts: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CustomPlayer {
    pub name: String,
    pub path: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AppSettings {
    pub tmdb_api_key: String,
    pub player_path: String,
    pub max_crawl_depth: usize,
    pub download_dir: String,
    pub auto_launch_windows_default: bool,
    pub custom_players: Vec<CustomPlayer>,
}

impl Default for AppSettings {
    fn default() -> Self {
        let default_dl = dirs::video_dir()
            .or_else(dirs::download_dir)
            .unwrap_or_else(|| std::path::PathBuf::from("."))
            .join("FTPConnect");
        Self {
            tmdb_api_key: String::new(),
            player_path: String::new(),
            max_crawl_depth: 5,
            download_dir: default_dl.to_string_lossy().to_string(),
            auto_launch_windows_default: true,
            custom_players: Vec::new(),
        }
    }
}

pub fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.2} GB", b / GB)
    } else if b >= MB {
        format!("{:.1} MB", b / MB)
    } else if b >= KB {
        format!("{:.0} KB", b / KB)
    } else if bytes > 0 {
        format!("{bytes} B")
    } else {
        "—".to_string()
    }
}

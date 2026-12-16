use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ServerKind {
    Ftp,
    HttpIndex,
    LocalFolder,
}

impl ServerKind {
    pub fn label(self) -> &'static str {
        match self {
            ServerKind::Ftp => "FTP",
            ServerKind::HttpIndex => "HTTP Index",
            ServerKind::LocalFolder => "Local Folder",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServerConfig {
    pub id: String,
    pub name: String,
    pub kind: ServerKind,
    pub host_or_url: String,
    pub port: Option<u16>,
    pub username: Option<String>,
    pub password: Option<String>,
    pub root_path: String,
    #[serde(default)]
    pub exclude_folders: String,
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum MediaCategory {
    #[default]
    Auto,
    Movie,
    Series,
    Anime,
    Documentary,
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
    #[serde(default)]
    pub category: MediaCategory,
    pub title: String,
    pub year: Option<u16>,
    pub season: Option<u16>,
    pub episode: Option<u16>,
    pub quality: Option<String>,
    pub tmdb_key: Option<String>,
    #[serde(default)]
    pub sidecar_subtitle_path: Option<String>,
    pub added_ts: i64,
}

impl MediaItem {
    pub fn effective_category(&self, tmdb: Option<&TmdbMetadata>) -> MediaCategory {
        if let Some(meta) = tmdb {
            let genres_lower: Vec<String> = meta.genres.iter().map(|g| g.to_lowercase()).collect();
            if genres_lower.iter().any(|g| g.contains("documentary")) {
                return MediaCategory::Documentary;
            }
            if genres_lower.iter().any(|g| g.contains("animation"))
                && (self.category == MediaCategory::Anime
                    || meta.original_language.as_deref() == Some("ja"))
            {
                return MediaCategory::Anime;
            }
        }
        match self.category {
            MediaCategory::Auto => match self.kind {
                MediaKind::Episode => MediaCategory::Series,
                MediaKind::Other => MediaCategory::Other,
                MediaKind::Movie => MediaCategory::Movie,
            },
            c => c,
        }
    }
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
    #[serde(default)]
    pub original_language: Option<String>,
    pub poster_local_path: Option<String>,
    pub backdrop_local_path: Option<String>,
    pub fetched_ts: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WatchHistoryEntry {
    pub media_id: String,
    pub title: String,
    pub subtitle: String,
    #[serde(default)]
    pub position_secs: f64,
    #[serde(default)]
    pub duration_secs: f64,
    pub watched_ts: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CustomPlayer {
    pub name: String,
    pub path: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CustomPlaylist {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub item_keys: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AppSettings {
    pub tmdb_api_key: String,
    pub opensubtitles_api_key: String,
    pub player_path: String,
    pub max_crawl_depth: usize,
    pub download_dir: String,
    pub auto_launch_windows_default: bool,
    pub custom_players: Vec<CustomPlayer>,
    // Theme settings
    pub theme_preset: String,
    pub accent_override: String,
    pub card_density: String,
    pub corner_style: String,
    pub reduced_motion: Option<bool>,
    // MX Player preferences
    pub sub_font_size: i32,
    #[serde(default = "default_sub_size_pct")]
    pub sub_size_pct: i32,
    #[serde(default = "default_sub_bottom_offset")]
    pub sub_bottom_offset: i32,
    pub sub_color: String,
    pub sub_bg_style: String,
    pub sub_bold: bool,
    pub sub_italic: bool,
    pub skip_seconds: i32,
    #[serde(default = "default_show_skip_intro")]
    pub show_skip_intro: bool,
    #[serde(default = "default_skip_intro_seconds")]
    pub skip_intro_seconds: i32,
    #[serde(default = "default_aniskip_enabled")]
    pub aniskip_enabled: bool,
    #[serde(default = "default_skip_chapters_enabled")]
    pub skip_chapters_enabled: bool,
    #[serde(default)]
    pub aniskip_auto_skip: bool,
    #[serde(default = "default_show_chapter_markers")]
    pub show_chapter_markers: bool,
    pub autoplay_next: bool,
    pub hw_accel: bool,
    pub audio_preset: String,
    pub auto_sync_hours: i32,
    pub download_speed_limit_mbps: i32,
    pub start_at_startup: bool,
    #[serde(default)]
    pub start_minimized: bool,
    pub close_to_tray: bool,
    pub onboarding_completed: bool,
    #[serde(default)]
    pub discord_rpc: bool,
    #[serde(default = "default_lang_pref")]
    pub preferred_audio_lang: String,
    #[serde(default = "default_lang_pref")]
    pub preferred_sub_lang: String,
    // Trakt scrobbling & watched sync
    #[serde(default)]
    pub trakt_client_id: String,
    #[serde(default)]
    pub trakt_client_secret: String,
    #[serde(default)]
    pub trakt_access_token: String,
    #[serde(default)]
    pub trakt_refresh_token: String,
    #[serde(default)]
    pub trakt_token_expires_at: i64,
    #[serde(default)]
    pub trakt_username: String,
    #[serde(default = "default_trakt_scrobble_enabled")]
    pub trakt_scrobble_enabled: bool,
    #[serde(default)]
    pub last_used_source_label: String,
    #[serde(default)]
    pub last_used_source_tab: i32,
    #[serde(default)]
    pub show_track_prefs: std::collections::HashMap<String, (String, String)>,
    #[serde(default = "default_trakt_scrobble_enabled")]
    pub trakt_auto_sync_startup: bool,
    #[serde(default)]
    pub library_statuses: std::collections::HashMap<String, String>,
    #[serde(default)]
    pub user_ratings: std::collections::HashMap<String, u8>,
    #[serde(default = "default_max_concurrent_downloads")]
    pub max_concurrent_downloads: i32,
    #[serde(default)]
    pub smart_autoplay_best_stream: bool,
    #[serde(default = "default_preferred_stream_quality")]
    pub preferred_stream_quality: String,
    #[serde(default = "default_pref_all")]
    pub pref_content_language: String,
    #[serde(default)]
    pub pref_favorite_genres: String,
    #[serde(default = "default_pref_discovery_sort")]
    pub pref_discovery_sort: String,
    #[serde(default = "default_cache_size_limit_mb")]
    pub cache_size_limit_mb: i32,
}

impl Default for AppSettings {
    fn default() -> Self {
        let default_dl = dirs::video_dir()
            .or_else(dirs::download_dir)
            .unwrap_or_else(|| std::path::PathBuf::from("."))
            .join("VeloFTP");
        Self {
            tmdb_api_key: String::new(),
            opensubtitles_api_key: String::new(),
            player_path: String::new(),
            max_crawl_depth: 8,
            download_dir: default_dl.to_string_lossy().to_string(),
            auto_launch_windows_default: true,
            custom_players: Vec::new(),
            theme_preset: "Midnight Cinema".to_string(),
            accent_override: "Theme Default".to_string(),
            card_density: "Comfortable".to_string(),
            corner_style: "Modern".to_string(),
            reduced_motion: None,
            sub_font_size: 22,
            sub_size_pct: 100,
            sub_bottom_offset: 36,
            sub_color: "White".to_string(),
            sub_bg_style: "Translucent Box".to_string(),
            sub_bold: true,
            sub_italic: false,
            skip_seconds: 10,
            show_skip_intro: true,
            skip_intro_seconds: 85,
            aniskip_enabled: true,
            skip_chapters_enabled: true,
            aniskip_auto_skip: false,
            show_chapter_markers: true,
            autoplay_next: true,
            hw_accel: true,
            audio_preset: "Normal".to_string(),
            auto_sync_hours: 0,
            download_speed_limit_mbps: 0,
            start_at_startup: false,
            start_minimized: false,
            close_to_tray: false,
            onboarding_completed: false,
            discord_rpc: false,
            preferred_audio_lang: "Default".to_string(),
            preferred_sub_lang: "Default".to_string(),
            trakt_client_id: String::new(),
            trakt_client_secret: String::new(),
            trakt_access_token: String::new(),
            trakt_refresh_token: String::new(),
            trakt_token_expires_at: 0,
            trakt_username: String::new(),
            trakt_scrobble_enabled: true,
            last_used_source_label: String::new(),
            last_used_source_tab: 0,
            show_track_prefs: std::collections::HashMap::new(),
            trakt_auto_sync_startup: true,
            library_statuses: std::collections::HashMap::new(),
            user_ratings: std::collections::HashMap::new(),
            max_concurrent_downloads: 2,
            smart_autoplay_best_stream: false,
            preferred_stream_quality: "1080p".to_string(),
            pref_content_language: "All".to_string(),
            pref_favorite_genres: String::new(),
            pref_discovery_sort: "Trending".to_string(),
            cache_size_limit_mb: 500,
        }
    }
}

fn default_pref_all() -> String {
    "All".to_string()
}

fn default_pref_discovery_sort() -> String {
    "Trending".to_string()
}

fn default_cache_size_limit_mb() -> i32 {
    500
}

fn default_max_concurrent_downloads() -> i32 {
    2
}

fn default_preferred_stream_quality() -> String {
    "1080p".to_string()
}

fn default_trakt_scrobble_enabled() -> bool {
    true
}

fn default_sub_size_pct() -> i32 {
    100
}

fn default_sub_bottom_offset() -> i32 {
    36
}

fn default_show_skip_intro() -> bool {
    true
}

fn default_aniskip_enabled() -> bool {
    true
}

fn default_skip_chapters_enabled() -> bool {
    true
}

fn default_skip_intro_seconds() -> i32 {
    85
}

fn default_show_chapter_markers() -> bool {
    true
}

fn default_lang_pref() -> String {
    "Default".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TorrentAddon {
    pub id: String,
    pub manifest_url: String,
    pub manifest_json: String,
    pub enabled: bool,
    pub installed_ts: i64,
    pub updated_ts: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[allow(dead_code)]
pub struct TorrentSettings {
    pub p2p_warning_acknowledged: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TorrentLibraryEntry {
    pub key: String, // "movie:{tmdb_id}" or "tv:{tmdb_id}"
    pub tmdb_id: u64,
    pub imdb_id: Option<String>,
    pub media_type: String, // "movie" or "tv"
    pub title: String,
    pub overview: String,
    pub poster_path: Option<String>,
    pub backdrop_path: Option<String>,
    pub release_year: Option<String>,
    pub rating: Option<f32>,
    pub seasons: Vec<TorrentSeasonSnapshot>,
    pub added_ts: i64,
    pub refreshed_ts: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TorrentSeasonSnapshot {
    pub season_number: u32,
    pub episodes: Vec<TorrentEpisodeSnapshot>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TorrentEpisodeSnapshot {
    pub season_number: u32,
    pub episode_number: u32,
    pub name: String,
    pub overview: String,
    pub air_date: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TorrentProgress {
    pub key: String, // "movie:{tmdb_id}" or "tv:{tmdb_id}:{season}:{episode}"
    pub position_secs: f64,
    pub duration_secs: f64,
    pub watched: bool,
    pub updated_ts: i64,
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

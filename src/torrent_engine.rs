use anyhow::{anyhow, Context, Result};
use librqbit::api::TorrentIdOrHash;
use librqbit::{
    AddTorrent, AddTorrentOptions, AddTorrentResponse, ManagedTorrent, Session, SessionOptions,
};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{Mutex, OnceCell};
use tracing::{info, warn};

const FALLBACK_TRACKERS: &[&str] = &[
    "udp://tracker.opentrackr.org:1337/announce",
    "udp://open.stealth.si:80/announce",
    "udp://tracker.torrent.eu.org:451/announce",
    "udp://tracker.bittor.pw:1337/announce",
    "udp://public.popcorn-tracker.org:6969/announce",
    "udp://tracker.dler.org:6969/announce",
    "udp://exodus.desync.com:6969/announce",
    "udp://open.demonii.com:1337/announce",
];

const VIDEO_EXTENSIONS: &[&str] = &[
    "mkv", "mp4", "avi", "mov", "webm", "m4v", "ts", "m2ts", "wmv", "flv", "mpg", "mpeg",
];

#[derive(Clone)]
#[allow(dead_code)]
pub struct PreparedTorrent {
    pub info_hash: String,
    pub torrent_id: usize,
    pub handle: Arc<ManagedTorrent>,
    pub file_idx: usize,
    pub file_name: String,
    pub file_size: u64,
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct TorrentStats {
    pub progress_pct: f64,
    pub download_mbps: f64,
    pub peers_live: usize,
    pub state: String,
}

struct ActiveTorrent {
    torrent_id: usize,
    handle: Arc<ManagedTorrent>,
    file_idx: usize,
    file_name: String,
    file_size: u64,
}

pub struct TorrentEngine {
    cache_dir: PathBuf,
    session: OnceCell<Arc<Session>>,
    active: Mutex<HashMap<String, ActiveTorrent>>,
}

impl TorrentEngine {
    pub fn new(cache_dir: PathBuf) -> Self {
        Self {
            cache_dir,
            session: OnceCell::new(),
            active: Mutex::new(HashMap::new()),
        }
    }

    pub fn default_cache_dir() -> PathBuf {
        std::env::temp_dir().join("VeloFTP").join("torrent-cache")
    }

    async fn get_or_init_session(&self) -> Result<Arc<Session>> {
        let cache_dir = self.cache_dir.clone();
        self.session
            .get_or_try_init(|| async move {
                std::fs::create_dir_all(&cache_dir)
                    .with_context(|| format!("Failed to create torrent cache dir {:?}", cache_dir))?;

                let opts = SessionOptions {
                    persistence: None,
                    fastresume: false,
                    ..Default::default()
                };

                info!("Initializing pure-Rust BitTorrent engine (librqbit) in {:?}", cache_dir);
                Session::new_with_opts(cache_dir, opts)
                    .await
                    .context("Failed to start librqbit session")
            })
            .await
            .cloned()
    }

    /// Add (or reuse) a torrent by info_hash, wait for metadata, select the target file,
    /// and configure librqbit to only download that file.
    pub async fn prepare_torrent(
        &self,
        info_hash: &str,
        requested_file_idx: Option<u32>,
        raw_trackers: &[String],
    ) -> Result<PreparedTorrent> {
        let normalized_hash = info_hash.trim().to_ascii_lowercase();

        // Reuse if already active with the same hash & file
        {
            let active = self.active.lock().await;
            if let Some(existing) = active.get(&normalized_hash) {
                let target_idx = requested_file_idx.map(|i| i as usize).unwrap_or(existing.file_idx);
                if target_idx == existing.file_idx {
                    return Ok(PreparedTorrent {
                        info_hash: normalized_hash,
                        torrent_id: existing.torrent_id,
                        handle: existing.handle.clone(),
                        file_idx: existing.file_idx,
                        file_name: existing.file_name.clone(),
                        file_size: existing.file_size,
                    });
                }
            }
        }

        let session = self.get_or_init_session().await?;
        let magnet = build_magnet_uri(&normalized_hash, raw_trackers)?;

        let add_opts = AddTorrentOptions {
            overwrite: true,
            ..Default::default()
        };

        let response = session
            .add_torrent(AddTorrent::from_url(&magnet), Some(add_opts))
            .await
            .context("Failed to add torrent to librqbit session")?;

        let (torrent_id, handle) = match response {
            AddTorrentResponse::Added(id, handle) => (id, handle),
            AddTorrentResponse::AlreadyManaged(id, handle) => (id, handle),
            AddTorrentResponse::ListOnly(_) => {
                return Err(anyhow!("Unexpected list-only torrent response"));
            }
        };

        // Wait for torrent metadata with timeout
        tokio::time::timeout(Duration::from_secs(45), handle.wait_until_initialized())
            .await
            .map_err(|_| anyhow!("Timed out waiting for torrent metadata (no peers/trackers responded)"))?
            .context("Failed to initialize torrent metadata")?;

        // Inspect files and choose the target video file
        let files: Vec<(usize, String, u64)> = handle.with_metadata(|meta| {
            meta.info
                .iter_file_details()
                .enumerate()
                .map(|(idx, f)| {
                    let name = f.filename.to_string();
                    (idx, name, f.len)
                })
                .collect::<Vec<_>>()
        })?;

        if files.is_empty() {
            return Err(anyhow!("Torrent contains no files"));
        }

        let (file_idx, file_name, file_size) = select_target_file(&files, requested_file_idx)?;

        // Restrict download to only the selected file
        let mut only_files = HashSet::new();
        only_files.insert(file_idx);
        if let Err(e) = session.update_only_files(&handle, &only_files).await {
            warn!("Failed to restrict torrent to selected file {}: {e:#}", file_idx);
        }

        info!(
            "Torrent ready: {} -> file [{}] '{}' ({} bytes)",
            normalized_hash, file_idx, file_name, file_size
        );

        let prepared = PreparedTorrent {
            info_hash: normalized_hash.clone(),
            torrent_id,
            handle: handle.clone(),
            file_idx,
            file_name: file_name.clone(),
            file_size,
        };

        self.active.lock().await.insert(
            normalized_hash,
            ActiveTorrent {
                torrent_id,
                handle,
                file_idx,
                file_name,
                file_size,
            },
        );

        Ok(prepared)
    }

    pub async fn open_stream(
        prepared: &PreparedTorrent,
    ) -> Result<impl tokio::io::AsyncRead + tokio::io::AsyncSeek + Unpin + Send + 'static> {
        prepared
            .handle
            .clone()
            .stream(prepared.file_idx)
            .await
            .context("Failed to open torrent file stream")
    }

    #[allow(dead_code)]
    pub async fn get_stats(&self, info_hash: &str) -> Option<TorrentStats> {
        let key = info_hash.trim().to_ascii_lowercase();
        let active = self.active.lock().await;
        let entry = active.get(&key)?;
        let stats = entry.handle.stats();
        let progress_pct = if stats.total_bytes > 0 {
            (stats.progress_bytes as f64 / stats.total_bytes as f64) * 100.0
        } else {
            0.0
        };
        let (download_mbps, peers_live) = if let Some(live) = &stats.live {
            (
                live.download_speed.mbps,
                live.snapshot.peer_stats.live as usize,
            )
        } else {
            (0.0, 0)
        };
        Some(TorrentStats {
            progress_pct,
            download_mbps,
            peers_live,
            state: format!("{:?}", stats.state),
        })
    }

    pub async fn stop_torrent(&self, info_hash: &str) {
        let key = info_hash.trim().to_ascii_lowercase();
        let removed = self.active.lock().await.remove(&key);
        if let Some(entry) = removed {
            if let Some(session) = self.session.get() {
                if let Err(e) = session
                    .delete(TorrentIdOrHash::Id(entry.torrent_id), true)
                    .await
                {
                    warn!("Failed to delete torrent {}: {e:#}", entry.torrent_id);
                }
            }
        }
    }

    #[allow(dead_code)]
    pub async fn stop_all(&self) {
        let entries: Vec<ActiveTorrent> = {
            let mut active = self.active.lock().await;
            active.drain().map(|(_, v)| v).collect()
        };
        if let Some(session) = self.session.get() {
            for entry in entries {
                let _ = session
                    .delete(TorrentIdOrHash::Id(entry.torrent_id), true)
                    .await;
            }
        }
    }
}

pub fn sanitize_trackers(raw_trackers: &[String]) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();

    for raw in raw_trackers {
        let trimmed = raw.trim();
        let cleaned = trimmed.strip_prefix("tracker:").unwrap_or(trimmed).trim();
        if cleaned.starts_with("udp://")
            || cleaned.starts_with("http://")
            || cleaned.starts_with("https://")
            || cleaned.starts_with("wss://")
        {
            if seen.insert(cleaned.to_string()) {
                out.push(cleaned.to_string());
            }
        }
    }

    for &fallback in FALLBACK_TRACKERS {
        if seen.insert(fallback.to_string()) {
            out.push(fallback.to_string());
        }
    }

    out
}

pub fn build_magnet_uri(info_hash: &str, raw_trackers: &[String]) -> Result<String> {
    let hash = info_hash.trim();
    let is_v1_hex = hash.len() == 40 && hash.chars().all(|c| c.is_ascii_hexdigit());
    let is_v1_b32 = hash.len() == 32 && hash.chars().all(|c| c.is_ascii_alphanumeric());
    let is_v2_hex = hash.len() == 64 && hash.chars().all(|c| c.is_ascii_hexdigit());
    let is_v2_multi =
        hash.starts_with("1220") && hash.len() == 68 && hash.chars().all(|c| c.is_ascii_hexdigit());

    let mut magnet = if is_v1_hex || is_v1_b32 {
        format!("magnet:?xt=urn:btih:{hash}")
    } else if is_v2_hex {
        format!("magnet:?xt=urn:btmh:1220{hash}")
    } else if is_v2_multi {
        format!("magnet:?xt=urn:btmh:{hash}")
    } else {
        return Err(anyhow!("Invalid BitTorrent info_hash: {hash}"));
    };

    for tracker in sanitize_trackers(raw_trackers) {
        let encoded = percent_encoding::utf8_percent_encode(
            &tracker,
            percent_encoding::NON_ALPHANUMERIC,
        );
        magnet.push_str("&tr=");
        magnet.push_str(&encoded.to_string());
    }

    Ok(magnet)
}

pub fn select_target_file(
    files: &[(usize, String, u64)],
    requested_idx: Option<u32>,
) -> Result<(usize, String, u64)> {
    if files.is_empty() {
        return Err(anyhow!("No files in torrent"));
    }

    if let Some(req) = requested_idx {
        if let Some(found) = files.iter().find(|(idx, _, _)| *idx == req as usize) {
            return Ok(found.clone());
        }
    }

    // Prefer largest video file
    let best_video = files
        .iter()
        .filter(|(_, name, _)| {
            let ext = name
                .rsplit('.')
                .next()
                .map(|s| s.to_ascii_lowercase())
                .unwrap_or_default();
            VIDEO_EXTENSIONS.contains(&ext.as_str())
        })
        .max_by_key(|(_, _, size)| *size);

    if let Some(v) = best_video {
        return Ok(v.clone());
    }

    // Fallback to largest file overall
    files
        .iter()
        .max_by_key(|(_, _, size)| *size)
        .cloned()
        .ok_or_else(|| anyhow!("No selectable file in torrent"))
}

pub fn content_type_for_filename(name: &str) -> &'static str {
    match name
        .rsplit('.')
        .next()
        .map(|s| s.to_ascii_lowercase())
        .as_deref()
    {
        Some("mp4") | Some("m4v") => "video/mp4",
        Some("mkv") => "video/x-matroska",
        Some("webm") => "video/webm",
        Some("avi") => "video/x-msvideo",
        Some("mov") => "video/quicktime",
        Some("ts") | Some("m2ts") => "video/mp2t",
        Some("wmv") => "video/x-ms-wmv",
        Some("flv") => "video/x-flv",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_build_magnet_uri_v1_with_trackers() {
        let hash = "0123456789abcdef0123456789abcdef01234567";
        let trackers = vec![
            "tracker:udp://custom.tracker:1337/announce".to_string(),
            "dht:0123456789abcdef0123456789abcdef01234567".to_string(),
        ];
        let magnet = build_magnet_uri(hash, &trackers).unwrap();
        assert!(magnet.starts_with("magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567"));
        assert!(magnet.contains("custom"));
        assert!(!magnet.contains("dht"));
    }

    #[test]
    fn test_select_target_file_prefers_largest_video() {
        let files = vec![
            (0, "README.txt".to_string(), 1024),
            (1, "Sample/sample.mkv".to_string(), 50_000_000),
            (2, "Movie.2024.1080p.mkv".to_string(), 2_500_000_000),
            (3, "Archive.bin".to_string(), 3_000_000_000),
        ];
        let (idx, name, _) = select_target_file(&files, None).unwrap();
        assert_eq!(idx, 2);
        assert_eq!(name, "Movie.2024.1080p.mkv");

        let (idx_req, _, _) = select_target_file(&files, Some(1)).unwrap();
        assert_eq!(idx_req, 1);
    }

    #[test]
    fn test_content_type_detection() {
        assert_eq!(content_type_for_filename("episode.mkv"), "video/x-matroska");
        assert_eq!(content_type_for_filename("movie.MP4"), "video/mp4");
        assert_eq!(content_type_for_filename("unknown.bin"), "application/octet-stream");
    }
}

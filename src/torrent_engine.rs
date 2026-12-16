#[cfg(feature = "torrent-engine")]
mod engine {
    use libtorrent_sys as lt;
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};
    use tracing::{debug, error, info, warn};
    use uuid::Uuid;

    pub fn libtorrent_version() -> String {
        unsafe {
            let version = lt::ffi::version();
            std::ffi::CStr::from_ptr(version)
                .to_string_lossy()
                .into_owned()
        }
    }

    #[derive(Debug, Clone)]
    pub struct TorrentFileInfo {
        pub index: u32,
        pub name: String,
        pub size: u64,
    }

    #[derive(Debug, Clone)]
    pub struct TorrentMetadata {
        pub info_hash_v1: Option<String>,
        pub info_hash_v2: Option<String>,
        pub name: String,
        pub files: Vec<TorrentFileInfo>,
        pub total_size: u64,
        pub piece_length: u32,
        pub num_pieces: u32,
    }

    #[derive(Debug)]
    pub struct TorrentSession {
        pub session: lt::ffi::session,
        pub handle: lt::ffi::torrent_handle,
        pub session_dir: PathBuf,
        pub metadata: Option<TorrentMetadata>,
        pub selected_file_index: Option<u32>,
    }

    #[derive(Debug)]
    pub enum EngineError {
        SessionCreationFailed(String),
        MetadataTimeout,
        NoFilesFound,
        InvalidFileIndex,
        InsufficientDiskSpace,
        LibtorrentError(String),
    }

    impl std::fmt::Display for EngineError {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            match self {
                EngineError::SessionCreationFailed(e) => write!(f, "Failed to create libtorrent session: {}", e),
                EngineError::MetadataTimeout => write!(f, "Metadata fetch timeout"),
                EngineError::NoFilesFound => write!(f, "No files found in torrent"),
                EngineError::InvalidFileIndex => write!(f, "Invalid file index"),
                EngineError::InsufficientDiskSpace => write!(f, "Insufficient disk space"),
                EngineError::LibtorrentError(e) => write!(f, "Libtorrent error: {}", e),
            }
        }
    }

    impl std::error::Error for EngineError {}

    #[derive(Clone)]
    pub struct EngineConfig {
        pub cache_dir: PathBuf,
        pub max_metadata_wait_secs: u64,
        pub max_metadata_size_mb: u64,
        pub enable_dht: bool,
        pub enable_pex: bool,
        pub enable_lsd: bool,
        pub addon_trackers: Vec<String>,
    }

    impl Default for EngineConfig {
        fn default() -> Self {
            Self {
                cache_dir: std::env::temp_dir().join("AnimeP").join("torrent-cache"),
                max_metadata_wait_secs: 30,
                max_metadata_size_mb: 100,
                enable_dht: true,
                enable_pex: true,
                enable_lsd: true,
                addon_trackers: Vec::new(),
            }
        }
    }

    pub struct TorrentEngine {
        session: lt::ffi::session,
        config: EngineConfig,
        active_torrents: Arc<Mutex<HashMap<String, TorrentSession>>>,
    }

    impl TorrentEngine {
        pub fn new(config: EngineConfig) -> Result<Self, EngineError> {
            std::fs::create_dir_all(&config.cache_dir).map_err(|e| {
                EngineError::SessionCreationFailed(format!("Failed to create cache dir: {}", e))
            })?;

            let mut settings = lt::ffi::session_settings::default();

            settings.set_str(lt::ffi::settings_pack::dht_bootstrap_nodes, "");
            settings.set_int(lt::ffi::settings_pack::alert_mask,
                lt::ffi::alert::error_notification |
                lt::ffi::alert::storage_notification |
                lt::ffi::alert::stats_notification |
                lt::ffi::alert::progress_notification |
                lt::ffi::alert::status_notification |
                lt::ffi::alert::piece_notification);

            settings.set_bool(lt::ffi::settings_pack::enable_dht, config.enable_dht);
            settings.set_bool(lt::ffi::settings_pack::enable_pex, config.enable_pex);
            settings.set_bool(lt::ffi::settings_pack::enable_lsd, config.enable_lsd);

            settings.set_bool(lt::ffi::settings_pack::upnp_ignore, true);
            settings.set_bool(lt::ffi::settings_pack::natpmp_ignore, true);

            settings.set_int(lt::ffi::settings_pack::disk_io_write_mode, 0);
            settings.set_int(lt::ffi::settings_pack::disk_io_read_mode, 0);

            let session = lt::ffi::session::new(settings)
                .map_err(|e| EngineError::SessionCreationFailed(e.to_string()))?;

            Ok(Self {
                session,
                config,
                active_torrents: Arc::new(Mutex::new(HashMap::new())),
            })
        }

        pub fn add_magnet(&self, magnet_uri: &str, trackers: Vec<String>) -> Result<String, EngineError> {
            let params = lt::ffi::add_torrent_params::default();

            params.set_str(lt::ffi::add_torrent_params::url, magnet_uri);

            let mut all_trackers = trackers;
            all_trackers.extend(self.config.addon_trackers.clone());

            for tracker in all_trackers {
                params.add_tracker(tracker);
            }

            let session_dir = self.config.cache_dir.join(Uuid::new_v4().to_string());
            std::fs::create_dir_all(&session_dir).map_err(|e| {
                EngineError::SessionCreationFailed(format!("Failed to create session dir: {}", e))
            })?;

            params.set_str(lt::ffi::add_torrent_params::save_path, session_dir.to_string_lossy().to_string());
            params.set_int(lt::ffi::add_torrent_params::storage_mode, lt::ffi::storage_mode_t::storage_mode_sparse);

            let handle = self.session.add_torrent(params)
                .map_err(|e| EngineError::LibtorrentError(e.to_string()))?;

            let torrent_id = Uuid::new_v4().to_string();
            let torrent_session = TorrentSession {
                session: self.session.clone(),
                handle,
                session_dir,
                metadata: None,
                selected_file_index: None,
            };

            self.active_torrents.lock().unwrap().insert(torrent_id.clone(), torrent_session);
            Ok(torrent_id)
        }

        pub fn add_info_hash(&self, info_hash: &str, file_index: Option<u32>, trackers: Vec<String>) -> Result<String, EngineError> {
            let is_v1 = info_hash.len() == 40 && info_hash.chars().all(|c| c.is_ascii_hexdigit());
            let is_v2 = info_hash.len() == 64 && info_hash.chars().all(|c| c.is_ascii_hexdigit());

            if !is_v1 && !is_v2 {
                return Err(EngineError::InvalidFileIndex);
            }

            let magnet_uri = if is_v1 {
                format!("magnet:?xt=urn:btih:{}", info_hash)
            } else {
                format!("magnet:?xt=urn:btmh:1220{}", info_hash)
            };

            self.add_magnet(&magnet_uri, trackers)
        }

        pub async fn wait_for_metadata(&self, torrent_id: &str, timeout_secs: u64) -> Result<TorrentMetadata, EngineError> {
            let start = Instant::now();
            let timeout = Duration::from_secs(timeout_secs);

            loop {
                if let Some(session) = self.active_torrents.lock().unwrap().get(torrent_id) {
                    let status = session.handle.status();

                    if status.has_metadata {
                        let torrent_info = status.get_torrent_info();
                        let files: Vec<TorrentFileInfo> = (0..torrent_info.num_files())
                            .map(|i| {
                                let fi = torrent_info.file_at(i);
                                TorrentFileInfo {
                                    index: i,
                                    name: fi.path().to_string(),
                                    size: fi.size(),
                                }
                            })
                            .collect();

                        let metadata = TorrentMetadata {
                            info_hash_v1: Some(hex::encode(torrent_info.info_hash().as_bytes())),
                            info_hash_v2: if torrent_info.info_hash_v2().is_valid() {
                                Some(hex::encode(torrent_info.info_hash_v2().as_bytes()))
                            } else {
                                None
                            },
                            name: torrent_info.name().to_string(),
                            files,
                            total_size: torrent_info.total_size(),
                            piece_length: torrent_info.piece_length(),
                            num_pieces: torrent_info.num_pieces(),
                        };

                        if let Some(session_mut) = self.active_torrents.lock().unwrap().get_mut(torrent_id) {
                            session_mut.metadata = Some(metadata.clone());
                        }

                        return Ok(metadata);
                    }

                    if status.error != 0 {
                        return Err(EngineError::LibtorrentError(format!("Torrent error: {}", status.error)));
                    }
                }

                if start.elapsed() >= timeout {
                    return Err(EngineError::MetadataTimeout);
                }

                tokio::time::sleep(Duration::from_millis(500)).await;
            }
        }

        pub fn select_file(&self, torrent_id: &str, file_index: Option<u32>) -> Result<u32, EngineError> {
            let mut torrents = self.active_torrents.lock().unwrap();
            let session = torrents.get_mut(torrent_id).ok_or(EngineError::LibtorrentError("Torrent not found".to_string()))?;

            let metadata = session.metadata.as_ref().ok_or(EngineError::NoFilesFound)?;

            if metadata.files.is_empty() {
                return Err(EngineError::NoFilesFound);
            }

            let selected = if let Some(idx) = file_index {
                if idx >= metadata.files.len() as u32 {
                    return Err(EngineError::InvalidFileIndex);
                }
                idx
            } else {
                // Select largest file
                metadata.files.iter()
                    .enumerate()
                    .max_by_key(|(_, f)| f.size)
                    .map(|(i, _)| i as u32)
                    .unwrap_or(0)
            };

            session.selected_file_index = Some(selected);
            session.handle.file_priority(selected, 7);
            for (i, _) in metadata.files.iter().enumerate() {
                if i as u32 != selected {
                    session.handle.file_priority(i as u32, 0);
                }
            }

            Ok(selected)
        }

        pub fn get_metadata(&self, torrent_id: &str) -> Option<TorrentMetadata> {
            self.active_torrents.lock().unwrap()
                .get(torrent_id)
                .and_then(|s| s.metadata.clone())
        }

        pub fn remove_torrent(&self, torrent_id: &str) -> Result<(), EngineError> {
            let mut torrents = self.active_torrents.lock().unwrap();
            if let Some(session) = torrents.remove(torrent_id) {
                session.handle.pause();
                self.session.remove_torrent(session.handle);
                let _ = std::fs::remove_dir_all(&session.session_dir);
            }
            Ok(())
        }

        pub fn create_range_reader(&self, torrent_id: &str, file_index: u32, offset: u64, length: u64) -> Result<RangeReader, EngineError> {
            let session = self.active_torrents.lock().unwrap()
                .get(torrent_id)
                .ok_or(EngineError::LibtorrentError("Torrent not found".to_string()))?;

            let metadata = session.metadata.as_ref().ok_or(EngineError::NoFilesFound)?;
            if file_index >= metadata.files.len() as u32 {
                return Err(EngineError::InvalidFileIndex);
            }

            let file = &metadata.files[file_index as usize];
            if offset + length > file.size {
                return Err(EngineError::InvalidFileIndex);
            }

            let handle = session.handle.clone();
            let piece_length = metadata.piece_length;

            Ok(RangeReader {
                handle,
                file_index,
                offset,
                length,
                piece_length,
                read: 0,
                buffer: Vec::new(),
                buffer_start: 0,
            })
        }
    }

    pub struct RangeReader {
        handle: lt::ffi::torrent_handle,
        file_index: u32,
        offset: u64,
        length: u64,
        piece_length: u32,
        read: u64,
        buffer: Vec<u8>,
        buffer_start: u64,
    }

    impl RangeReader {
        pub async fn read_piece(&mut self, piece_index: u32) -> Result<&[u8], EngineError> {
            let piece_data = self.handle.read_piece(piece_index)
                .map_err(|e| EngineError::LibtorrentError(format!("Read piece failed: {}", e)))?;

            Ok(piece_data.as_slice())
        }

        pub fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<usize, EngineError> {
            let piece_index = (offset / self.piece_length as u64) as u32;
            let piece_offset = (offset % self.piece_length as u64) as usize;

            let piece_data = self.handle.read_piece(piece_index)
                .map_err(|e| EngineError::LibtorrentError(format!("Read piece failed: {}", e)))?;

            let bytes_to_copy = std::cmp::min(buf.len(), piece_data.len() - piece_offset);
            buf[..bytes_to_copy].copy_from_slice(&piece_data[piece_offset..piece_offset + bytes_to_copy]);

            Ok(bytes_to_copy)
        }
    }

    pub fn parse_magnet_info_hash(magnet: &str) -> Option<(String, Vec<String>)> {
        let url = url::Url::parse(magnet).ok()?;
        let mut info_hash = None;
        let mut trackers = Vec::new();

        for (key, value) in url.query_pairs() {
            match key.as_ref() {
                "xt" => {
                    if let Some(hash) = value.strip_prefix("urn:btih:") {
                        info_hash = Some(hash.to_string());
                    } else if let Some(hash) = value.strip_prefix("urn:btmh:") {
                        info_hash = Some(hash.to_string());
                    }
                }
                "tr" => trackers.push(value.to_string()),
                _ => {}
            }
        }

        info_hash.map(|h| (h, trackers))
    }
}

#[cfg(not(feature = "torrent-engine"))]
mod engine {
    #[allow(dead_code)]
    pub fn libtorrent_version() -> String {
        "libtorrent not available (torrent-engine feature disabled)".to_string()
    }
}

#[allow(unused_imports)]
pub use engine::libtorrent_version;

#[cfg(feature = "torrent-engine")]
pub use engine::{TorrentEngine, EngineConfig, EngineError, TorrentMetadata, TorrentFileInfo, parse_magnet_info_hash};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_libtorrent_version_report() {
        let version = libtorrent_version();
        assert!(!version.is_empty());

        #[cfg(feature = "torrent-engine")]
        {
            assert!(!version.contains("not available"));
            println!("libtorrent version: {}", version);
        }

        #[cfg(not(feature = "torrent-engine"))]
        {
            assert!(version.contains("not available"));
        }
    }

    #[test]
    fn test_parse_magnet_info_hash() {
        #[cfg(feature = "torrent-engine")]
        {
            let magnet = "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&tr=http://tracker.com/announce";
            let result = engine::parse_magnet_info_hash(magnet);
            assert!(result.is_some());
            let (hash, trackers) = result.unwrap();
            assert_eq!(hash, "0123456789abcdef0123456789abcdef01234567");
            assert_eq!(trackers.len(), 1);
            assert!(trackers[0].contains("tracker.com"));
        }
    }
}
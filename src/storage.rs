use crate::models::{
    AppSettings, CustomPlaylist, MediaItem, ServerConfig, TmdbMetadata, TorrentAddon,
    TorrentLibraryEntry, TorrentProgress, TorrentSettings, WatchHistoryEntry,
};
use anyhow::{Context, Result};
use redb::{Database, ReadableTable, TableDefinition};
use serde::{de::DeserializeOwned, Serialize};
use std::path::{Path, PathBuf};
use std::sync::Arc;

const SERVERS_TABLE: TableDefinition<&str, &[u8]> = TableDefinition::new("servers");
const MEDIA_TABLE: TableDefinition<&str, &[u8]> = TableDefinition::new("media_items");
const TMDB_TABLE: TableDefinition<&str, &[u8]> = TableDefinition::new("tmdb_cache");
const HISTORY_TABLE: TableDefinition<&str, &[u8]> = TableDefinition::new("watch_history");
const SETTINGS_TABLE: TableDefinition<&str, &[u8]> = TableDefinition::new("settings");
const WATCHLIST_TABLE: TableDefinition<&str, &[u8]> = TableDefinition::new("watchlist");
const WATCHED_TABLE: TableDefinition<&str, &[u8]> = TableDefinition::new("watched");
const PLAYLISTS_TABLE: TableDefinition<&str, &[u8]> = TableDefinition::new("playlists");
const TORRENT_ADDONS_TABLE: TableDefinition<&str, &[u8]> = TableDefinition::new("torrent_addons");
const TORRENT_SETTINGS_TABLE: TableDefinition<&str, &[u8]> = TableDefinition::new("torrent_settings");
const TORRENT_LIBRARY_TABLE: TableDefinition<&str, &[u8]> = TableDefinition::new("torrent_library");
const TORRENT_PROGRESS_TABLE: TableDefinition<&str, &[u8]> = TableDefinition::new("torrent_progress");
const SETTINGS_KEY: &str = "app_settings";
#[allow(dead_code)]
const TORRENT_SETTINGS_KEY: &str = "torrent_settings";

#[derive(Clone)]
pub struct Storage {
    /// Stores show/movie data: indexed media paths, TMDB metadata cache, and Library snapshots (`media.redb`)
    media_db: Arc<Database>,
    /// Stores user data: settings, preferences, API keys, servers, plugins, watched/watchlist/history/progress (`userdata.redb`)
    user_db: Arc<Database>,
    data_dir: PathBuf,
}

impl Storage {
    pub fn open_default() -> Result<Self> {
        let base = dirs::data_local_dir().unwrap_or_else(|| PathBuf::from("."));
        let velo_dir = base.join("AnimeP");

        std::fs::create_dir_all(&velo_dir)?;
        std::fs::create_dir_all(velo_dir.join("posters"))?;

        Self::open_in(&velo_dir)
    }

    pub fn open_in(data_dir: &Path) -> Result<Self> {
        std::fs::create_dir_all(data_dir)
            .with_context(|| format!("Failed to create data dir {}", data_dir.display()))?;
        std::fs::create_dir_all(data_dir.join("posters"))?;

        let legacy_path = data_dir.join("veloftp.redb");
        let media_path = data_dir.join("media.redb");
        let user_path = data_dir.join("userdata.redb");
        let needs_legacy_migration =
            legacy_path.exists() && (!media_path.exists() || !user_path.exists());

        let media_db = Database::create(&media_path)
            .with_context(|| format!("Failed to open media redb at {}", media_path.display()))?;
        let user_db = Database::create(&user_path)
            .with_context(|| format!("Failed to open user redb at {}", user_path.display()))?;

        // Ensure media DB tables exist up front
        {
            let write_txn = media_db.begin_write()?;
            {
                let _ = write_txn.open_table(MEDIA_TABLE)?;
                let _ = write_txn.open_table(TMDB_TABLE)?;
                let _ = write_txn.open_table(TORRENT_LIBRARY_TABLE)?;
            }
            write_txn.commit()?;
        }

        // Ensure user DB tables exist up front
        {
            let write_txn = user_db.begin_write()?;
            {
                let _ = write_txn.open_table(SERVERS_TABLE)?;
                let _ = write_txn.open_table(HISTORY_TABLE)?;
                let _ = write_txn.open_table(SETTINGS_TABLE)?;
                let _ = write_txn.open_table(WATCHLIST_TABLE)?;
                let _ = write_txn.open_table(WATCHED_TABLE)?;
                let _ = write_txn.open_table(PLAYLISTS_TABLE)?;
                let _ = write_txn.open_table(TORRENT_ADDONS_TABLE)?;
                let _ = write_txn.open_table(TORRENT_SETTINGS_TABLE)?;
                let _ = write_txn.open_table(TORRENT_PROGRESS_TABLE)?;
            }
            write_txn.commit()?;
        }

        // One-time automatic lossless migration from legacy single veloftp.redb
        if needs_legacy_migration {
            if let Err(e) = Self::migrate_legacy_db(&legacy_path, &media_db, &user_db) {
                tracing::warn!(
                    "Legacy DB migration from {} failed: {e:#}",
                    legacy_path.display()
                );
            }
        }

        Ok(Self {
            media_db: Arc::new(media_db),
            user_db: Arc::new(user_db),
            data_dir: data_dir.to_path_buf(),
        })
    }

    fn copy_table_if_exists(
        legacy_read: &redb::ReadTransaction,
        target_write: &redb::WriteTransaction,
        table_def: TableDefinition<&str, &[u8]>,
    ) -> Result<usize> {
        let Ok(src) = legacy_read.open_table(table_def) else {
            return Ok(0);
        };
        let mut dst = target_write.open_table(table_def)?;
        let mut count = 0usize;
        for entry in src.iter()? {
            let (k, v) = entry?;
            if dst.get(k.value())?.is_none() {
                dst.insert(k.value(), v.value())?;
                count += 1;
            }
        }
        Ok(count)
    }

    fn migrate_legacy_db(
        legacy_path: &Path,
        media_db: &Database,
        user_db: &Database,
    ) -> Result<()> {
        let mut media_rows = 0usize;
        let mut user_rows = 0usize;
        {
            let legacy_db = Database::open(legacy_path)
                .with_context(|| format!("Failed to open legacy DB {}", legacy_path.display()))?;
            let read_txn = legacy_db.begin_read()?;

            let media_write = media_db.begin_write()?;
            media_rows += Self::copy_table_if_exists(&read_txn, &media_write, MEDIA_TABLE)?;
            media_rows += Self::copy_table_if_exists(&read_txn, &media_write, TMDB_TABLE)?;
            media_rows +=
                Self::copy_table_if_exists(&read_txn, &media_write, TORRENT_LIBRARY_TABLE)?;
            media_write.commit()?;

            let user_write = user_db.begin_write()?;
            user_rows += Self::copy_table_if_exists(&read_txn, &user_write, SERVERS_TABLE)?;
            user_rows += Self::copy_table_if_exists(&read_txn, &user_write, HISTORY_TABLE)?;
            user_rows += Self::copy_table_if_exists(&read_txn, &user_write, SETTINGS_TABLE)?;
            user_rows += Self::copy_table_if_exists(&read_txn, &user_write, WATCHLIST_TABLE)?;
            user_rows += Self::copy_table_if_exists(&read_txn, &user_write, WATCHED_TABLE)?;
            user_rows += Self::copy_table_if_exists(&read_txn, &user_write, PLAYLISTS_TABLE)?;
            user_rows += Self::copy_table_if_exists(&read_txn, &user_write, TORRENT_ADDONS_TABLE)?;
            user_rows +=
                Self::copy_table_if_exists(&read_txn, &user_write, TORRENT_SETTINGS_TABLE)?;
            user_rows +=
                Self::copy_table_if_exists(&read_txn, &user_write, TORRENT_PROGRESS_TABLE)?;
            user_write.commit()?;
        }

        let backup_path = legacy_path.with_extension("redb.bak");
        let _ = std::fs::rename(legacy_path, &backup_path);
        tracing::info!(
            "Migrated legacy veloftp.redb -> media.redb ({media_rows} rows) + userdata.redb ({user_rows} rows); backup at {}",
            backup_path.display()
        );
        Ok(())
    }

    pub fn posters_dir(&self) -> PathBuf {
        self.data_dir.join("posters")
    }

    pub fn list_servers(&self) -> Result<Vec<ServerConfig>> {
        Self::read_all(&self.user_db, SERVERS_TABLE)
    }

    pub fn upsert_server(&self, server: &ServerConfig) -> Result<()> {
        Self::put_json(&self.user_db, SERVERS_TABLE, &server.id, server)
    }

    pub fn delete_server(&self, server_id: &str) -> Result<()> {
        {
            let write_txn = self.user_db.begin_write()?;
            {
                let mut servers = write_txn.open_table(SERVERS_TABLE)?;
                servers.remove(server_id)?;
            }
            write_txn.commit()?;
        }
        {
            let write_txn = self.media_db.begin_write()?;
            {
                let mut media = write_txn.open_table(MEDIA_TABLE)?;
                let to_remove: Vec<String> = media
                    .iter()?
                    .filter_map(|entry| {
                        let (k, v) = entry.ok()?;
                        let item: MediaItem = serde_json::from_slice(v.value()).ok()?;
                        if item.server_id == server_id {
                            Some(k.value().to_string())
                        } else {
                            None
                        }
                    })
                    .collect();

                for key in to_remove {
                    media.remove(key.as_str())?;
                }
            }
            write_txn.commit()?;
        }
        Ok(())
    }

    pub fn upsert_media_batch(&self, items: &[MediaItem]) -> Result<()> {
        if items.is_empty() {
            return Ok(());
        }
        let write_txn = self.media_db.begin_write()?;
        {
            let mut media = write_txn.open_table(MEDIA_TABLE)?;
            for item in items {
                let bytes = serde_json::to_vec(item)?;
                media.insert(item.id.as_str(), bytes.as_slice())?;
            }
        }
        write_txn.commit()?;
        Ok(())
    }

    pub fn replace_server_media(&self, server_id: &str, items: &[MediaItem]) -> Result<()> {
        let write_txn = self.media_db.begin_write()?;
        {
            let mut media = write_txn.open_table(MEDIA_TABLE)?;
            let existing: Vec<String> = media
                .iter()?
                .filter_map(|entry| {
                    let (k, v) = entry.ok()?;
                    let item: MediaItem = serde_json::from_slice(v.value()).ok()?;
                    if item.server_id == server_id {
                        Some(k.value().to_string())
                    } else {
                        None
                    }
                })
                .collect();

            for key in existing {
                media.remove(key.as_str())?;
            }

            for item in items {
                let bytes = serde_json::to_vec(item)?;
                media.insert(item.id.as_str(), bytes.as_slice())?;
            }
        }
        write_txn.commit()?;
        Ok(())
    }

    pub fn list_media(&self) -> Result<Vec<MediaItem>> {
        Self::read_all(&self.media_db, MEDIA_TABLE)
    }

    pub fn get_media(&self, id: &str) -> Result<Option<MediaItem>> {
        Self::get_json(&self.media_db, MEDIA_TABLE, id)
    }

    pub fn get_tmdb(&self, key: &str) -> Result<Option<TmdbMetadata>> {
        Self::get_json(&self.media_db, TMDB_TABLE, key)
    }

    pub fn put_tmdb(&self, meta: &TmdbMetadata) -> Result<()> {
        Self::put_json(&self.media_db, TMDB_TABLE, &meta.key, meta)
    }

    pub fn list_tmdb(&self) -> Result<Vec<TmdbMetadata>> {
        Self::read_all(&self.media_db, TMDB_TABLE)
    }

    pub fn record_watch(&self, entry: &WatchHistoryEntry) -> Result<()> {
        Self::put_json(&self.user_db, HISTORY_TABLE, &entry.media_id, entry)
    }

    pub fn list_history(&self) -> Result<Vec<WatchHistoryEntry>> {
        let mut items: Vec<WatchHistoryEntry> = Self::read_all(&self.user_db, HISTORY_TABLE)?;
        items.sort_by(|a, b| b.watched_ts.cmp(&a.watched_ts));
        Ok(items)
    }

    pub fn remove_history(&self, media_id: &str) -> Result<()> {
        let write_txn = self.user_db.begin_write()?;
        {
            let mut table = write_txn.open_table(HISTORY_TABLE)?;
            table.remove(media_id)?;
        }
        write_txn.commit()?;
        Ok(())
    }

    pub fn clear_history(&self) -> Result<()> {
        let write_txn = self.user_db.begin_write()?;
        {
            let mut table = write_txn.open_table(HISTORY_TABLE)?;
            let keys: Vec<String> = table
                .iter()?
                .filter_map(|r| r.ok().map(|(k, _)| k.value().to_string()))
                .collect();
            for k in keys {
                table.remove(k.as_str())?;
            }
        }
        write_txn.commit()?;
        Ok(())
    }

    pub fn get_settings(&self) -> Result<AppSettings> {
        Ok(Self::get_json(&self.user_db, SETTINGS_TABLE, SETTINGS_KEY)?.unwrap_or_default())
    }

    pub fn save_settings(&self, settings: &AppSettings) -> Result<()> {
        Self::put_json(&self.user_db, SETTINGS_TABLE, SETTINGS_KEY, settings)
    }

    pub fn list_watchlist(&self) -> Result<std::collections::HashSet<String>> {
        Self::read_keys(&self.user_db, WATCHLIST_TABLE)
    }

    pub fn toggle_watchlist(&self, key: &str) -> Result<bool> {
        Self::toggle_flag(&self.user_db, WATCHLIST_TABLE, key)
    }

    pub fn list_watched(&self) -> Result<std::collections::HashSet<String>> {
        Self::read_keys(&self.user_db, WATCHED_TABLE)
    }

    pub fn set_watched(&self, key: &str, watched: bool) -> Result<()> {
        let write_txn = self.user_db.begin_write()?;
        {
            let mut table = write_txn.open_table(WATCHED_TABLE)?;
            if watched {
                table.insert(key, b"1".as_slice())?;
            } else {
                table.remove(key)?;
            }
        }
        write_txn.commit()?;
        Ok(())
    }

    pub fn toggle_watched(&self, key: &str) -> Result<bool> {
        Self::toggle_flag(&self.user_db, WATCHED_TABLE, key)
    }

    pub fn list_playlists(&self) -> Result<Vec<CustomPlaylist>> {
        let mut list: Vec<CustomPlaylist> = Self::read_all(&self.user_db, PLAYLISTS_TABLE)?;
        list.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
        Ok(list)
    }

    pub fn upsert_playlist(&self, playlist: &CustomPlaylist) -> Result<()> {
        Self::put_json(&self.user_db, PLAYLISTS_TABLE, &playlist.id, playlist)
    }

    pub fn delete_playlist(&self, id: &str) -> Result<()> {
        let write_txn = self.user_db.begin_write()?;
        {
            let mut table = write_txn.open_table(PLAYLISTS_TABLE)?;
            table.remove(id)?;
        }
        write_txn.commit()?;
        Ok(())
    }

    pub fn toggle_playlist_item(&self, playlist_id: &str, item_key: &str) -> Result<bool> {
        let Some(mut pl) =
            Self::get_json::<CustomPlaylist>(&self.user_db, PLAYLISTS_TABLE, playlist_id)?
        else {
            return Ok(false);
        };
        let added = if let Some(pos) = pl.item_keys.iter().position(|k| k == item_key) {
            pl.item_keys.remove(pos);
            false
        } else {
            pl.item_keys.push(item_key.to_string());
            true
        };
        self.upsert_playlist(&pl)?;
        Ok(added)
    }

    pub fn prune_orphan_media(&self) -> Result<usize> {
        let valid_servers: std::collections::HashSet<String> = self
            .list_servers()?
            .into_iter()
            .map(|s| s.id)
            .collect();
        let write_txn = self.media_db.begin_write()?;
        let removed;
        {
            let mut media = write_txn.open_table(MEDIA_TABLE)?;
            let to_remove: Vec<String> = media
                .iter()?
                .filter_map(|entry| {
                    let (k, v) = entry.ok()?;
                    let item: MediaItem = serde_json::from_slice(v.value()).ok()?;
                    if !valid_servers.contains(&item.server_id) {
                        Some(k.value().to_string())
                    } else {
                        None
                    }
                })
                .collect();
            removed = to_remove.len();
            for key in to_remove {
                media.remove(key.as_str())?;
            }
        }
        write_txn.commit()?;
        Ok(removed)
    }

    pub fn poster_cache_stats(&self) -> (usize, u64) {
        let mut count = 0usize;
        let mut bytes = 0u64;
        if let Ok(entries) = std::fs::read_dir(self.posters_dir()) {
            for e in entries.flatten() {
                if let Ok(md) = e.metadata() {
                    if md.is_file() {
                        count += 1;
                        bytes += md.len();
                    }
                }
            }
        }
        (count, bytes)
    }

    pub fn clear_poster_cache(&self) -> Result<usize> {
        let mut removed = 0usize;
        if let Ok(entries) = std::fs::read_dir(self.posters_dir()) {
            for e in entries.flatten() {
                let p = e.path();
                if p.is_file() && std::fs::remove_file(&p).is_ok() {
                    removed += 1;
                }
            }
        }
        let write_txn = self.media_db.begin_write()?;
        {
            let mut table = write_txn.open_table(TMDB_TABLE)?;
            let keys: Vec<String> = table
                .iter()?
                .filter_map(|e| e.ok().map(|(k, _)| k.value().to_string()))
                .collect();
            for k in keys {
                table.remove(k.as_str())?;
            }
        }
        write_txn.commit()?;
        Ok(removed)
    }

    fn protected_library_cache_names(&self) -> std::collections::HashSet<String> {
        let mut protected = std::collections::HashSet::new();
        let sanitize = |size: &str, tmdb_path: &str| -> String {
            let trimmed = tmdb_path.trim().trim_start_matches('/');
            let safe: String = trimmed
                .chars()
                .map(|c| {
                    if c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-' {
                        c
                    } else {
                        '_'
                    }
                })
                .collect();
            format!("tmdb_{size}_{safe}")
        };
        if let Ok(entries) = self.list_torrent_library() {
            for e in entries {
                if let Some(ref p) = e.poster_path {
                    protected.insert(sanitize("w342", p));
                }
                if let Some(ref b) = e.backdrop_path {
                    protected.insert(sanitize("w780", b));
                }
            }
        }
        let watchlist = self.list_watchlist().unwrap_or_default();
        let watched = self.list_watched().unwrap_or_default();
        if let Ok(all_tmdb) = self.list_tmdb() {
            for meta in all_tmdb {
                let in_lib = watchlist.contains(&meta.key)
                    || watched.contains(&format!("cw:{}", meta.key));
                if in_lib {
                    if let Some(ref p) = meta.poster_local_path {
                        if let Some(name) = std::path::Path::new(p).file_name().and_then(|n| n.to_str()) {
                            protected.insert(name.to_string());
                        }
                    }
                    if let Some(ref b) = meta.backdrop_local_path {
                        if let Some(name) = std::path::Path::new(b).file_name().and_then(|n| n.to_str()) {
                            protected.insert(name.to_string());
                        }
                    }
                }
            }
        }
        protected
    }

    /// Count & size of non-Library cached files (temporary posters/stills + torrent cache).
    pub fn non_library_cache_stats(&self) -> (usize, u64) {
        let protected = self.protected_library_cache_names();
        let mut count = 0usize;
        let mut bytes = 0u64;
        if let Ok(entries) = std::fs::read_dir(self.posters_dir()) {
            for e in entries.flatten() {
                let name = e.file_name().to_string_lossy().to_string();
                if protected.contains(&name) {
                    continue;
                }
                if let Ok(md) = e.metadata() {
                    if md.is_file() {
                        count += 1;
                        bytes += md.len();
                    }
                }
            }
        }
        let torrent_cache = crate::torrent_engine::TorrentEngine::default_cache_dir();
        if torrent_cache.exists() {
            let mut stack = vec![torrent_cache];
            while let Some(dir) = stack.pop() {
                if let Ok(rd) = std::fs::read_dir(&dir) {
                    for e in rd.flatten() {
                        let p = e.path();
                        if p.is_dir() {
                            stack.push(p);
                        } else if let Ok(md) = e.metadata() {
                            count += 1;
                            bytes += md.len();
                        }
                    }
                }
            }
        }
        (count, bytes)
    }

    /// Clear non-Library poster/still cache + torrent temp cache while keeping all Library artwork intact.
    pub fn clear_non_library_cache(&self) -> Result<(usize, u64)> {
        let protected = self.protected_library_cache_names();
        let mut removed = 0usize;
        let mut freed_bytes = 0u64;
        if let Ok(entries) = std::fs::read_dir(self.posters_dir()) {
            for e in entries.flatten() {
                let name = e.file_name().to_string_lossy().to_string();
                if protected.contains(&name) {
                    continue;
                }
                let p = e.path();
                if p.is_file() {
                    let len = e.metadata().map(|m| m.len()).unwrap_or(0);
                    if std::fs::remove_file(&p).is_ok() {
                        removed += 1;
                        freed_bytes += len;
                    }
                }
            }
        }
        let torrent_cache = crate::torrent_engine::TorrentEngine::default_cache_dir();
        if torrent_cache.exists() {
            let mut stack = vec![torrent_cache];
            while let Some(dir) = stack.pop() {
                if let Ok(rd) = std::fs::read_dir(&dir) {
                    for e in rd.flatten() {
                        let p = e.path();
                        if p.is_dir() {
                            stack.push(p);
                        } else {
                            let len = e.metadata().map(|m| m.len()).unwrap_or(0);
                            if std::fs::remove_file(&p).is_ok() {
                                removed += 1;
                                freed_bytes += len;
                            }
                        }
                    }
                }
            }
        }
        Ok((removed, freed_bytes))
    }

    /// Evict oldest non-Library cached files when cache exceeds `limit_mb` (0 = unlimited).
    pub fn enforce_cache_limit_mb(&self, limit_mb: i32) -> Result<usize> {
        if limit_mb <= 0 {
            return Ok(0);
        }
        let max_bytes = (limit_mb as u64) * 1024 * 1024;
        let protected = self.protected_library_cache_names();
        let mut files: Vec<(std::time::SystemTime, u64, PathBuf)> = Vec::new();
        let mut total_bytes = 0u64;

        if let Ok(entries) = std::fs::read_dir(self.posters_dir()) {
            for e in entries.flatten() {
                let name = e.file_name().to_string_lossy().to_string();
                if protected.contains(&name) {
                    continue;
                }
                if let Ok(md) = e.metadata() {
                    if md.is_file() {
                        let mtime = md.modified().unwrap_or(std::time::UNIX_EPOCH);
                        let len = md.len();
                        total_bytes += len;
                        files.push((mtime, len, e.path()));
                    }
                }
            }
        }

        if total_bytes <= max_bytes {
            return Ok(0);
        }

        files.sort_by_key(|(t, _, _)| *t);
        let mut evicted = 0usize;
        for (_, len, path) in files {
            if total_bytes <= max_bytes {
                break;
            }
            if std::fs::remove_file(&path).is_ok() {
                total_bytes = total_bytes.saturating_sub(len);
                evicted += 1;
            }
        }
        Ok(evicted)
    }

    fn read_keys(
        db: &Database,
        table_def: TableDefinition<&str, &[u8]>,
    ) -> Result<std::collections::HashSet<String>> {
        let read_txn = db.begin_read()?;
        let table = read_txn.open_table(table_def)?;
        let mut set = std::collections::HashSet::new();
        for entry in table.iter()? {
            let (k, _) = entry?;
            set.insert(k.value().to_string());
        }
        Ok(set)
    }

    fn toggle_flag(
        db: &Database,
        table_def: TableDefinition<&str, &[u8]>,
        key: &str,
    ) -> Result<bool> {
        let write_txn = db.begin_write()?;
        let now_present = {
            let mut table = write_txn.open_table(table_def)?;
            let exists = table.get(key)?.is_some();
            if exists {
                table.remove(key)?;
                false
            } else {
                table.insert(key, b"1".as_slice())?;
                true
            }
        };
        write_txn.commit()?;
        Ok(now_present)
    }

    fn put_json<T: Serialize>(
        db: &Database,
        table_def: TableDefinition<&str, &[u8]>,
        key: &str,
        value: &T,
    ) -> Result<()> {
        let bytes = serde_json::to_vec(value)?;
        let write_txn = db.begin_write()?;
        {
            let mut table = write_txn.open_table(table_def)?;
            table.insert(key, bytes.as_slice())?;
        }
        write_txn.commit()?;
        Ok(())
    }

    fn get_json<T: DeserializeOwned>(
        db: &Database,
        table_def: TableDefinition<&str, &[u8]>,
        key: &str,
    ) -> Result<Option<T>> {
        let read_txn = db.begin_read()?;
        let table = read_txn.open_table(table_def)?;
        match table.get(key)? {
            Some(bytes) => Ok(Some(serde_json::from_slice(bytes.value())?)),
            None => Ok(None),
        }
    }

    fn read_all<T: DeserializeOwned>(
        db: &Database,
        table_def: TableDefinition<&str, &[u8]>,
    ) -> Result<Vec<T>> {
        let read_txn = db.begin_read()?;
        let table = read_txn.open_table(table_def)?;
        let mut out = Vec::new();
        for entry in table.iter()? {
            let (_, val) = entry?;
            match serde_json::from_slice::<T>(val.value()) {
                Ok(parsed) => out.push(parsed),
                Err(e) => tracing::warn!("Skipping corrupt database entry: {e}"),
            }
        }
        Ok(out)
    }

    pub fn list_torrent_addons(&self) -> Result<Vec<TorrentAddon>> {
        Self::read_all(&self.user_db, TORRENT_ADDONS_TABLE)
    }

    pub fn get_torrent_addon(&self, id: &str) -> Result<Option<TorrentAddon>> {
        Self::get_json(&self.user_db, TORRENT_ADDONS_TABLE, id)
    }

    pub fn upsert_torrent_addon(&self, addon: &TorrentAddon) -> Result<()> {
        Self::put_json(&self.user_db, TORRENT_ADDONS_TABLE, &addon.id, addon)
    }

    pub fn delete_torrent_addon(&self, id: &str) -> Result<()> {
        let write_txn = self.user_db.begin_write()?;
        {
            let mut table = write_txn.open_table(TORRENT_ADDONS_TABLE)?;
            table.remove(id)?;
        }
        write_txn.commit()?;
        Ok(())
    }

    #[allow(dead_code)]
    pub fn get_torrent_settings(&self) -> Result<TorrentSettings> {
        Self::get_json(&self.user_db, TORRENT_SETTINGS_TABLE, TORRENT_SETTINGS_KEY)
            .map(|opt| opt.unwrap_or(TorrentSettings {
                p2p_warning_acknowledged: false,
            }))
    }

    #[allow(dead_code)]
    pub fn save_torrent_settings(&self, settings: &TorrentSettings) -> Result<()> {
        Self::put_json(&self.user_db, TORRENT_SETTINGS_TABLE, TORRENT_SETTINGS_KEY, settings)
    }

    pub fn list_torrent_library(&self) -> Result<Vec<TorrentLibraryEntry>> {
        Self::read_all(&self.media_db, TORRENT_LIBRARY_TABLE)
    }

    pub fn get_torrent_library_entry(&self, key: &str) -> Result<Option<TorrentLibraryEntry>> {
        Self::get_json(&self.media_db, TORRENT_LIBRARY_TABLE, key)
    }

    pub fn upsert_torrent_library_entry(&self, entry: &TorrentLibraryEntry) -> Result<()> {
        Self::put_json(&self.media_db, TORRENT_LIBRARY_TABLE, &entry.key, entry)
    }

    pub fn delete_torrent_library_entry(&self, key: &str) -> Result<()> {
        let write_txn = self.media_db.begin_write()?;
        {
            let mut table = write_txn.open_table(TORRENT_LIBRARY_TABLE)?;
            table.remove(key)?;
        }
        write_txn.commit()?;
        Ok(())
    }

    #[allow(dead_code)]
    pub fn list_torrent_progress(&self) -> Result<Vec<TorrentProgress>> {
        Self::read_all(&self.user_db, TORRENT_PROGRESS_TABLE)
    }

    #[allow(dead_code)]
    pub fn get_torrent_progress(&self, key: &str) -> Result<Option<TorrentProgress>> {
        Self::get_json(&self.user_db, TORRENT_PROGRESS_TABLE, key)
    }

    pub fn upsert_torrent_progress(&self, progress: &TorrentProgress) -> Result<()> {
        Self::put_json(&self.user_db, TORRENT_PROGRESS_TABLE, &progress.key, progress)
    }

    #[allow(dead_code)]
    pub fn delete_torrent_progress(&self, key: &str) -> Result<()> {
        let write_txn = self.user_db.begin_write()?;
        {
            let mut table = write_txn.open_table(TORRENT_PROGRESS_TABLE)?;
            table.remove(key)?;
        }
        write_txn.commit()?;
        Ok(())
    }

    pub fn delete_torrent_progress_for_title(&self, tmdb_id: u64, media_type: &str) -> Result<()> {
        let prefix = format!("{}:{}", media_type, tmdb_id);
        let write_txn = self.user_db.begin_write()?;
        {
            let mut table = write_txn.open_table(TORRENT_PROGRESS_TABLE)?;
            let to_remove: Vec<String> = table
                .iter()?
                .filter_map(|entry| {
                    let (k, _) = entry.ok()?;
                    let key = k.value();
                    if key == prefix || key.starts_with(&format!("{}:", prefix)) {
                        Some(key.to_string())
                    } else {
                        None
                    }
                })
                .collect();

            for key in to_remove {
                table.remove(key.as_str())?;
            }
        }
        write_txn.commit()?;
        Ok(())
    }
}

#[cfg(test)]
mod torrent_storage_tests {
    use super::*;
    use crate::models::{TorrentSeasonSnapshot, TorrentEpisodeSnapshot};

    #[test]
    fn test_torrent_addon_crud() {
        let temp_dir = std::env::temp_dir().join("test_torrent_storage");
        let _ = std::fs::remove_dir_all(&temp_dir);
        std::fs::create_dir_all(&temp_dir).unwrap();

        let storage = Storage::open_in(&temp_dir).unwrap();

        let addon = TorrentAddon {
            id: "test-addon-1".to_string(),
            manifest_url: "https://example.com/manifest.json".to_string(),
            manifest_json: r#"{"id":"test","version":"1.0.0","name":"Test"}"#.to_string(),
            enabled: true,
            installed_ts: 1000,
            updated_ts: 1000,
        };

        // Test insert
        storage.upsert_torrent_addon(&addon).unwrap();

        // Test get
        let retrieved = storage.get_torrent_addon("test-addon-1").unwrap();
        assert!(retrieved.is_some());
        let retrieved = retrieved.unwrap();
        assert_eq!(retrieved.id, "test-addon-1");
        assert_eq!(retrieved.manifest_url, "https://example.com/manifest.json");
        assert!(retrieved.enabled);

        // Test list
        let addons = storage.list_torrent_addons().unwrap();
        assert_eq!(addons.len(), 1);

        // Test update
        let mut updated = retrieved.clone();
        updated.enabled = false;
        updated.updated_ts = 2000;
        storage.upsert_torrent_addon(&updated).unwrap();

        let retrieved2 = storage.get_torrent_addon("test-addon-1").unwrap().unwrap();
        assert!(!retrieved2.enabled);
        assert_eq!(retrieved2.updated_ts, 2000);

        // Test delete
        storage.delete_torrent_addon("test-addon-1").unwrap();
        let retrieved3 = storage.get_torrent_addon("test-addon-1").unwrap();
        assert!(retrieved3.is_none());

        // Cleanup
        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_torrent_settings() {
        let temp_dir = std::env::temp_dir().join("test_torrent_settings");
        let _ = std::fs::remove_dir_all(&temp_dir);
        std::fs::create_dir_all(&temp_dir).unwrap();

        let storage = Storage::open_in(&temp_dir).unwrap();

        // Test default settings
        let settings = storage.get_torrent_settings().unwrap();
        assert!(!settings.p2p_warning_acknowledged);

        // Test save
        let new_settings = TorrentSettings {
            p2p_warning_acknowledged: true,
        };
        storage.save_torrent_settings(&new_settings).unwrap();

        // Test get saved
        let retrieved = storage.get_torrent_settings().unwrap();
        assert!(retrieved.p2p_warning_acknowledged);

        // Cleanup
        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_old_database_compatibility() {
        let temp_dir = std::env::temp_dir().join("test_old_db_compat");
        let _ = std::fs::remove_dir_all(&temp_dir);
        std::fs::create_dir_all(&temp_dir).unwrap();

        // Create database with old schema (without torrent tables)
        {
            let db_path = temp_dir.join("veloftp.redb");
            let db = Database::create(&db_path).unwrap();
            let write_txn = db.begin_write().unwrap();
            {
                let _ = write_txn.open_table(SERVERS_TABLE).unwrap();
                let _ = write_txn.open_table(MEDIA_TABLE).unwrap();
                let _ = write_txn.open_table(SETTINGS_TABLE).unwrap();
            }
            write_txn.commit().unwrap();
        }

        // Open with new schema - should add torrent tables without error
        let storage = Storage::open_in(&temp_dir).unwrap();

        // Torrent tables should work
        let addons = storage.list_torrent_addons().unwrap();
        assert_eq!(addons.len(), 0);

        let settings = storage.get_torrent_settings().unwrap();
        assert!(!settings.p2p_warning_acknowledged);

        // Cleanup
        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_torrent_library_crud() {
        let temp_dir = std::env::temp_dir().join("test_torrent_library");
        let _ = std::fs::remove_dir_all(&temp_dir);
        std::fs::create_dir_all(&temp_dir).unwrap();

        let storage = Storage::open_in(&temp_dir).unwrap();

        let entry = TorrentLibraryEntry {
            key: "movie:12345".to_string(),
            tmdb_id: 12345,
            imdb_id: Some("tt1234567".to_string()),
            media_type: "movie".to_string(),
            title: "Test Movie".to_string(),
            overview: "Test overview".to_string(),
            poster_path: Some("/poster.jpg".to_string()),
            backdrop_path: Some("/backdrop.jpg".to_string()),
            release_year: Some("2023".to_string()),
            rating: Some(8.5),
            seasons: vec![],
            added_ts: 1000,
            refreshed_ts: 1000,
        };

        // Test insert
        storage.upsert_torrent_library_entry(&entry).unwrap();

        // Test get
        let retrieved = storage.get_torrent_library_entry("movie:12345").unwrap();
        assert!(retrieved.is_some());
        let retrieved = retrieved.unwrap();
        assert_eq!(retrieved.title, "Test Movie");
        assert_eq!(retrieved.imdb_id, Some("tt1234567".to_string()));

        // Test list
        let entries = storage.list_torrent_library().unwrap();
        assert_eq!(entries.len(), 1);

        // Test series with seasons
        let series_entry = TorrentLibraryEntry {
            key: "tv:67890".to_string(),
            tmdb_id: 67890,
            imdb_id: Some("tt6789012".to_string()),
            media_type: "tv".to_string(),
            title: "Test Series".to_string(),
            overview: "Test series overview".to_string(),
            poster_path: Some("/series_poster.jpg".to_string()),
            backdrop_path: Some("/series_backdrop.jpg".to_string()),
            release_year: Some("2022".to_string()),
            rating: Some(9.0),
            seasons: vec![
                TorrentSeasonSnapshot {
                    season_number: 1,
                    episodes: vec![
                        TorrentEpisodeSnapshot {
                            season_number: 1,
                            episode_number: 1,
                            name: "Pilot".to_string(),
                            overview: "First episode".to_string(),
                            air_date: Some("2022-01-01".to_string()),
                        },
                    ],
                },
            ],
            added_ts: 2000,
            refreshed_ts: 2000,
        };
        storage.upsert_torrent_library_entry(&series_entry).unwrap();

        let series = storage.get_torrent_library_entry("tv:67890").unwrap().unwrap();
        assert_eq!(series.seasons.len(), 1);
        assert_eq!(series.seasons[0].episodes.len(), 1);

        // Test delete
        storage.delete_torrent_library_entry("movie:12345").unwrap();
        assert!(storage.get_torrent_library_entry("movie:12345").unwrap().is_none());

        // Cleanup
        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_torrent_progress_crud() {
        let temp_dir = std::env::temp_dir().join("test_torrent_progress");
        let _ = std::fs::remove_dir_all(&temp_dir);
        std::fs::create_dir_all(&temp_dir).unwrap();

        let storage = Storage::open_in(&temp_dir).unwrap();

        let progress = TorrentProgress {
            key: "movie:12345".to_string(),
            position_secs: 120.5,
            duration_secs: 3600.0,
            watched: false,
            updated_ts: 1000,
        };

        // Test insert
        storage.upsert_torrent_progress(&progress).unwrap();

        // Test get
        let retrieved = storage.get_torrent_progress("movie:12345").unwrap();
        assert!(retrieved.is_some());
        let retrieved = retrieved.unwrap();
        assert_eq!(retrieved.position_secs, 120.5);
        assert_eq!(retrieved.duration_secs, 3600.0);

        // Test episode progress
        let ep_progress = TorrentProgress {
            key: "tv:67890:1:1".to_string(),
            position_secs: 300.0,
            duration_secs: 1800.0,
            watched: true,
            updated_ts: 2000,
        };
        storage.upsert_torrent_progress(&ep_progress).unwrap();

        // Test delete all progress for a title
        storage.delete_torrent_progress_for_title(67890, "tv").unwrap();
        assert!(storage.get_torrent_progress("tv:67890:1:1").unwrap().is_none());

        // Movie progress should still exist
        assert!(storage.get_torrent_progress("movie:12345").unwrap().is_some());

        // Cleanup
        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_split_databases_isolation_and_legacy_migration() {
        let temp_dir = std::env::temp_dir().join("test_split_dbs_migration");
        let _ = std::fs::remove_dir_all(&temp_dir);
        std::fs::create_dir_all(&temp_dir).unwrap();

        // 1. Seed a legacy single veloftp.redb with both user data and media data
        {
            let legacy_path = temp_dir.join("veloftp.redb");
            let db = Database::create(&legacy_path).unwrap();
            let write_txn = db.begin_write().unwrap();
            {
                let mut settings_tbl = write_txn.open_table(SETTINGS_TABLE).unwrap();
                let mut s = AppSettings::default();
                s.tmdb_api_key = "test-tmdb-key-123".to_string();
                s.trakt_client_id = "test-trakt-id".to_string();
                let bytes = serde_json::to_vec(&s).unwrap();
                settings_tbl.insert(SETTINGS_KEY, bytes.as_slice()).unwrap();

                let mut addons_tbl = write_txn.open_table(TORRENT_ADDONS_TABLE).unwrap();
                let addon = TorrentAddon {
                    id: "addon-1".to_string(),
                    manifest_url: "https://example.com/manifest.json".to_string(),
                    manifest_json: "{}".to_string(),
                    enabled: true,
                    installed_ts: 100,
                    updated_ts: 100,
                };
                let addon_bytes = serde_json::to_vec(&addon).unwrap();
                addons_tbl.insert("addon-1", addon_bytes.as_slice()).unwrap();

                let mut lib_tbl = write_txn.open_table(TORRENT_LIBRARY_TABLE).unwrap();
                let entry = TorrentLibraryEntry {
                    key: "movie:999".to_string(),
                    tmdb_id: 999,
                    imdb_id: Some("tt0000999".to_string()),
                    media_type: "movie".to_string(),
                    title: "Migrated Movie".to_string(),
                    overview: "Overview".to_string(),
                    poster_path: None,
                    backdrop_path: None,
                    release_year: Some("2025".to_string()),
                    rating: Some(8.0),
                    seasons: vec![],
                    added_ts: 100,
                    refreshed_ts: 100,
                };
                let lib_bytes = serde_json::to_vec(&entry).unwrap();
                lib_tbl.insert("movie:999", lib_bytes.as_slice()).unwrap();
            }
            write_txn.commit().unwrap();
        }

        // 2. Open with new Storage -> should create media.redb + userdata.redb and migrate + backup legacy
        {
            let storage = Storage::open_in(&temp_dir).unwrap();
            assert!(temp_dir.join("media.redb").exists());
            assert!(temp_dir.join("userdata.redb").exists());
            assert!(temp_dir.join("veloftp.redb.bak").exists());
            assert!(!temp_dir.join("veloftp.redb").exists());

            let settings = storage.get_settings().unwrap();
            assert_eq!(settings.tmdb_api_key, "test-tmdb-key-123");
            assert_eq!(settings.trakt_client_id, "test-trakt-id");
            assert_eq!(storage.list_torrent_addons().unwrap().len(), 1);
            assert_eq!(
                storage
                    .get_torrent_library_entry("movie:999")
                    .unwrap()
                    .unwrap()
                    .title,
                "Migrated Movie"
            );
        }

        // 3. Delete media.redb completely -> user settings, API keys, and plugins MUST remain intact
        std::fs::remove_file(temp_dir.join("media.redb")).unwrap();
        {
            let storage = Storage::open_in(&temp_dir).unwrap();
            assert!(storage.get_torrent_library_entry("movie:999").unwrap().is_none());
            let settings = storage.get_settings().unwrap();
            assert_eq!(settings.tmdb_api_key, "test-tmdb-key-123");
            assert_eq!(settings.trakt_client_id, "test-trakt-id");
            assert_eq!(storage.list_torrent_addons().unwrap().len(), 1);
        }

        let _ = std::fs::remove_dir_all(&temp_dir);
    }
}

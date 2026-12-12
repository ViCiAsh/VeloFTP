use crate::models::{
    AppSettings, CustomPlaylist, MediaItem, ServerConfig, TmdbMetadata, WatchHistoryEntry,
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
const SETTINGS_KEY: &str = "app_settings";

#[derive(Clone)]
pub struct Storage {
    db: Arc<Database>,
    data_dir: PathBuf,
}

impl Storage {
    pub fn open_default() -> Result<Self> {
        let base = dirs::data_local_dir().unwrap_or_else(|| PathBuf::from("."));
        let velo_dir = base.join("VeloFTP");
        let legacy_dir = base.join("FTPConnect");

        std::fs::create_dir_all(&velo_dir)?;
        std::fs::create_dir_all(velo_dir.join("posters"))?;

        let new_db = velo_dir.join("veloftp.redb");
        let old_db = legacy_dir.join("ftpconnect.redb");

        // One-time migration from legacy FTPConnect folder into VeloFTP folder
        if !new_db.exists() && old_db.exists() {
            let _ = std::fs::copy(&old_db, &new_db);
            let old_posters = legacy_dir.join("posters");
            let new_posters = velo_dir.join("posters");
            if let Ok(entries) = std::fs::read_dir(&old_posters) {
                for entry in entries.flatten() {
                    let src = entry.path();
                    if src.is_file() {
                        if let Some(name) = src.file_name() {
                            let _ = std::fs::copy(&src, new_posters.join(name));
                        }
                    }
                }
            }
        }

        Self::open_in(&velo_dir)
    }

    pub fn open_in(data_dir: &Path) -> Result<Self> {
        std::fs::create_dir_all(data_dir)
            .with_context(|| format!("Failed to create data dir {}", data_dir.display()))?;
        std::fs::create_dir_all(data_dir.join("posters"))?;

        let db_path = data_dir.join("veloftp.redb");
        let db = Database::create(&db_path)
            .with_context(|| format!("Failed to open redb at {}", db_path.display()))?;

        // Ensure all tables exist up front
        let write_txn = db.begin_write()?;
        {
            let _ = write_txn.open_table(SERVERS_TABLE)?;
            let _ = write_txn.open_table(MEDIA_TABLE)?;
            let _ = write_txn.open_table(TMDB_TABLE)?;
            let _ = write_txn.open_table(HISTORY_TABLE)?;
            let _ = write_txn.open_table(SETTINGS_TABLE)?;
            let _ = write_txn.open_table(WATCHLIST_TABLE)?;
            let _ = write_txn.open_table(WATCHED_TABLE)?;
            let _ = write_txn.open_table(PLAYLISTS_TABLE)?;
        }
        write_txn.commit()?;

        Ok(Self {
            db: Arc::new(db),
            data_dir: data_dir.to_path_buf(),
        })
    }

    pub fn posters_dir(&self) -> PathBuf {
        self.data_dir.join("posters")
    }

    pub fn list_servers(&self) -> Result<Vec<ServerConfig>> {
        self.read_all(SERVERS_TABLE)
    }

    pub fn upsert_server(&self, server: &ServerConfig) -> Result<()> {
        self.put_json(SERVERS_TABLE, &server.id, server)
    }

    pub fn delete_server(&self, server_id: &str) -> Result<()> {
        let write_txn = self.db.begin_write()?;
        {
            let mut servers = write_txn.open_table(SERVERS_TABLE)?;
            servers.remove(server_id)?;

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
        Ok(())
    }

    pub fn upsert_media_batch(&self, items: &[MediaItem]) -> Result<()> {
        if items.is_empty() {
            return Ok(());
        }
        let write_txn = self.db.begin_write()?;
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
        let write_txn = self.db.begin_write()?;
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
        self.read_all(MEDIA_TABLE)
    }

    pub fn get_media(&self, id: &str) -> Result<Option<MediaItem>> {
        self.get_json(MEDIA_TABLE, id)
    }

    pub fn get_tmdb(&self, key: &str) -> Result<Option<TmdbMetadata>> {
        self.get_json(TMDB_TABLE, key)
    }

    pub fn put_tmdb(&self, meta: &TmdbMetadata) -> Result<()> {
        self.put_json(TMDB_TABLE, &meta.key, meta)
    }

    pub fn list_tmdb(&self) -> Result<Vec<TmdbMetadata>> {
        self.read_all(TMDB_TABLE)
    }

    pub fn record_watch(&self, entry: &WatchHistoryEntry) -> Result<()> {
        self.put_json(HISTORY_TABLE, &entry.media_id, entry)
    }

    pub fn list_history(&self) -> Result<Vec<WatchHistoryEntry>> {
        let mut items: Vec<WatchHistoryEntry> = self.read_all(HISTORY_TABLE)?;
        items.sort_by(|a, b| b.watched_ts.cmp(&a.watched_ts));
        Ok(items)
    }

    pub fn remove_history(&self, media_id: &str) -> Result<()> {
        let write_txn = self.db.begin_write()?;
        {
            let mut table = write_txn.open_table(HISTORY_TABLE)?;
            table.remove(media_id)?;
        }
        write_txn.commit()?;
        Ok(())
    }

    pub fn clear_history(&self) -> Result<()> {
        let write_txn = self.db.begin_write()?;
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
        Ok(self.get_json(SETTINGS_TABLE, SETTINGS_KEY)?.unwrap_or_default())
    }

    pub fn save_settings(&self, settings: &AppSettings) -> Result<()> {
        self.put_json(SETTINGS_TABLE, SETTINGS_KEY, settings)
    }

    pub fn list_watchlist(&self) -> Result<std::collections::HashSet<String>> {
        self.read_keys(WATCHLIST_TABLE)
    }

    pub fn toggle_watchlist(&self, key: &str) -> Result<bool> {
        self.toggle_flag(WATCHLIST_TABLE, key)
    }

    pub fn list_watched(&self) -> Result<std::collections::HashSet<String>> {
        self.read_keys(WATCHED_TABLE)
    }

    pub fn set_watched(&self, key: &str, watched: bool) -> Result<()> {
        let write_txn = self.db.begin_write()?;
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
        self.toggle_flag(WATCHED_TABLE, key)
    }

    pub fn list_playlists(&self) -> Result<Vec<CustomPlaylist>> {
        let mut list: Vec<CustomPlaylist> = self.read_all(PLAYLISTS_TABLE)?;
        list.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
        Ok(list)
    }

    pub fn upsert_playlist(&self, playlist: &CustomPlaylist) -> Result<()> {
        self.put_json(PLAYLISTS_TABLE, &playlist.id, playlist)
    }

    pub fn delete_playlist(&self, id: &str) -> Result<()> {
        let write_txn = self.db.begin_write()?;
        {
            let mut table = write_txn.open_table(PLAYLISTS_TABLE)?;
            table.remove(id)?;
        }
        write_txn.commit()?;
        Ok(())
    }

    pub fn toggle_playlist_item(&self, playlist_id: &str, item_key: &str) -> Result<bool> {
        let Some(mut pl) = self.get_json::<CustomPlaylist>(PLAYLISTS_TABLE, playlist_id)? else {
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
        let write_txn = self.db.begin_write()?;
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
        let write_txn = self.db.begin_write()?;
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

    fn read_keys(
        &self,
        table_def: TableDefinition<&str, &[u8]>,
    ) -> Result<std::collections::HashSet<String>> {
        let read_txn = self.db.begin_read()?;
        let table = read_txn.open_table(table_def)?;
        let mut set = std::collections::HashSet::new();
        for entry in table.iter()? {
            let (k, _) = entry?;
            set.insert(k.value().to_string());
        }
        Ok(set)
    }

    fn toggle_flag(&self, table_def: TableDefinition<&str, &[u8]>, key: &str) -> Result<bool> {
        let write_txn = self.db.begin_write()?;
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
        &self,
        table_def: TableDefinition<&str, &[u8]>,
        key: &str,
        value: &T,
    ) -> Result<()> {
        let bytes = serde_json::to_vec(value)?;
        let write_txn = self.db.begin_write()?;
        {
            let mut table = write_txn.open_table(table_def)?;
            table.insert(key, bytes.as_slice())?;
        }
        write_txn.commit()?;
        Ok(())
    }

    fn get_json<T: DeserializeOwned>(
        &self,
        table_def: TableDefinition<&str, &[u8]>,
        key: &str,
    ) -> Result<Option<T>> {
        let read_txn = self.db.begin_read()?;
        let table = read_txn.open_table(table_def)?;
        match table.get(key)? {
            Some(bytes) => Ok(Some(serde_json::from_slice(bytes.value())?)),
            None => Ok(None),
        }
    }

    fn read_all<T: DeserializeOwned>(
        &self,
        table_def: TableDefinition<&str, &[u8]>,
    ) -> Result<Vec<T>> {
        let read_txn = self.db.begin_read()?;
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
}

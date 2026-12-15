use crate::models::{
    AppSettings, CustomPlaylist, MediaItem, ServerConfig, TmdbMetadata, TorrentAddon,
    TorrentSettings, WatchHistoryEntry,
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
const SETTINGS_KEY: &str = "app_settings";
const TORRENT_SETTINGS_KEY: &str = "torrent_settings";

#[derive(Clone)]
pub struct Storage {
    db: Arc<Database>,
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
            let _ = write_txn.open_table(TORRENT_ADDONS_TABLE)?;
            let _ = write_txn.open_table(TORRENT_SETTINGS_TABLE)?;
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

    pub fn list_torrent_addons(&self) -> Result<Vec<TorrentAddon>> {
        self.read_all(TORRENT_ADDONS_TABLE)
    }

    pub fn get_torrent_addon(&self, id: &str) -> Result<Option<TorrentAddon>> {
        self.get_json(TORRENT_ADDONS_TABLE, id)
    }

    pub fn upsert_torrent_addon(&self, addon: &TorrentAddon) -> Result<()> {
        self.put_json(TORRENT_ADDONS_TABLE, &addon.id, addon)
    }

    pub fn delete_torrent_addon(&self, id: &str) -> Result<()> {
        let write_txn = self.db.begin_write()?;
        {
            let mut table = write_txn.open_table(TORRENT_ADDONS_TABLE)?;
            table.remove(id)?;
        }
        write_txn.commit()?;
        Ok(())
    }

    pub fn get_torrent_settings(&self) -> Result<TorrentSettings> {
        self.get_json(TORRENT_SETTINGS_TABLE, TORRENT_SETTINGS_KEY)
            .map(|opt| opt.unwrap_or(TorrentSettings {
                p2p_warning_acknowledged: false,
            }))
    }

    pub fn save_torrent_settings(&self, settings: &TorrentSettings) -> Result<()> {
        self.put_json(TORRENT_SETTINGS_TABLE, TORRENT_SETTINGS_KEY, settings)
    }
}

#[cfg(test)]
mod torrent_storage_tests {
    use super::*;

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
}

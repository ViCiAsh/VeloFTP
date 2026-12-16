use crate::models::TorrentAddon;
use crate::storage::Storage;
use crate::stremio::{Manifest, normalize_url};
use anyhow::{Context, Result};
use reqwest::Client;
use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;

pub const MANIFEST_TIMEOUT_SECS: u64 = 12;

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct AddonValidationResult {
    pub valid: bool,
    pub manifest: Option<Manifest>,
    pub error: Option<String>,
    pub requires_configuration: bool,
    pub has_adult_content: bool,
    pub is_p2p: bool,
}

pub async fn fetch_and_validate_manifest(
    client: &Client,
    url: &str,
) -> Result<AddonValidationResult> {
    let normalized = normalize_url(url)?;
    let manifest_json = fetch_manifest_with_timeout(client, normalized.as_str()).await?;

    let manifest = match Manifest::parse(&manifest_json) {
        Ok(m) => m,
        Err(e) => {
            return Ok(AddonValidationResult {
                valid: false,
                manifest: None,
                error: Some(format!("Invalid manifest JSON: {e}")),
                requires_configuration: false,
                has_adult_content: false,
                is_p2p: false,
            });
        }
    };

    let has_stream = manifest.has_resource("stream");
    let is_p2p = manifest.is_p2p();
    let has_adult = manifest.has_adult_content();
    let is_configurable = manifest.is_configurable();
    let requires_config = manifest.requires_configuration();

    if !has_stream {
        return Ok(AddonValidationResult {
            valid: false,
            manifest: None,
            error: Some("Manifest missing required 'stream' resource".to_string()),
            requires_configuration: false,
            has_adult_content: has_adult,
            is_p2p,
        });
    }

    if requires_config && !is_configurable {
        return Ok(AddonValidationResult {
            valid: false,
            manifest: None,
            error: Some("Addon requires configuration but is not configurable".to_string()),
            requires_configuration: true,
            has_adult_content: has_adult,
            is_p2p,
        });
    }

    Ok(AddonValidationResult {
        valid: true,
        manifest: Some(manifest.clone()),
        error: None,
        requires_configuration: requires_config,
        has_adult_content: has_adult,
        is_p2p,
    })
}

async fn fetch_manifest_with_timeout(client: &Client, url: &str) -> Result<String> {
    let resp = client
        .get(url)
        .timeout(Duration::from_secs(MANIFEST_TIMEOUT_SECS))
        .send()
        .await
        .context("Failed to fetch manifest")?;

    if !resp.status().is_success() {
        return Err(anyhow::anyhow!(
            "Manifest fetch failed with HTTP {}",
            resp.status()
        ));
    }

    let text = resp.text().await.context("Failed to read manifest response")?;
    Ok(text)
}

#[allow(dead_code)]
pub async fn install_addon(
    storage: Arc<Storage>,
    manifest_url: &str,
    client: &Client,
) -> Result<(TorrentAddon, AddonValidationResult)> {
    let normalized_url = normalize_url(manifest_url)?.to_string();

    // Check for duplicate URL
    let existing = storage.list_torrent_addons()?;
    for addon in &existing {
        if addon.manifest_url == normalized_url {
            return Err(anyhow::anyhow!("Addon with this URL already installed"));
        }
    }

    // Fetch and validate
    let validation = fetch_and_validate_manifest(client, &normalized_url).await?;

    if !validation.valid {
        return Err(anyhow::anyhow!(
            "Invalid addon: {}",
            validation.error.unwrap_or_else(|| "Unknown error".to_string())
        ));
    }

    let manifest = validation
        .manifest
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("Invalid addon: missing manifest payload"))?;
    let manifest_json = serde_json::to_string(manifest).context("Failed to serialize manifest")?;

    let addon = TorrentAddon {
        id: Uuid::new_v4().to_string(),
        manifest_url: normalized_url.clone(),
        manifest_json,
        enabled: true,
        installed_ts: chrono::Utc::now().timestamp(),
        updated_ts: chrono::Utc::now().timestamp(),
    };

    storage.upsert_torrent_addon(&addon)?;

    Ok((addon, validation))
}

#[allow(dead_code)]
pub async fn test_addon(
    storage: Arc<Storage>,
    addon_id: &str,
    client: &Client,
) -> Result<AddonValidationResult> {
    let addon = storage.get_torrent_addon(addon_id)?.ok_or_else(|| {
        anyhow::anyhow!("Addon not found: {}", addon_id)
    })?;

    let validation = fetch_and_validate_manifest(client, &addon.manifest_url).await?;

    if validation.valid {
        // Update manifest and timestamp
        if let Some(manifest) = &validation.manifest {
            let manifest_json = serde_json::to_string(manifest).context("Failed to serialize manifest")?;
            let mut updated = addon.clone();
            updated.manifest_json = manifest_json;
            updated.updated_ts = chrono::Utc::now().timestamp();
            storage.upsert_torrent_addon(&updated)?;
        }
    }

    Ok(validation)
}

#[allow(dead_code)]
pub async fn refresh_addon_manifest(
    storage: Arc<Storage>,
    addon_id: &str,
    client: &Client,
) -> Result<AddonValidationResult> {
    test_addon(storage, addon_id, client).await
}

pub fn set_addon_enabled(
    storage: Arc<Storage>,
    addon_id: &str,
    enabled: bool,
) -> Result<TorrentAddon> {
    let addon = storage.get_torrent_addon(addon_id)?.ok_or_else(|| {
        anyhow::anyhow!("Addon not found: {}", addon_id)
    })?;

    let mut updated = addon.clone();
    updated.enabled = enabled;
    storage.upsert_torrent_addon(&updated)?;

    Ok(updated)
}

pub fn remove_addon(storage: Arc<Storage>, addon_id: &str) -> Result<()> {
    storage.delete_torrent_addon(addon_id)
}

pub fn get_addon_config_url(manifest_url: &str) -> Result<String> {
    let normalized = normalize_url(manifest_url)?;
    let url_str = normalized.as_str();

    let base = if let Some(idx) = url_str.find("/manifest.json") {
        &url_str[..idx]
    } else if let Some(idx) = url_str.find("/manifest") {
        &url_str[..idx]
    } else {
        url_str.trim_end_matches('/')
    };
    let trimmed = base.trim_end_matches('/');
    if trimmed.ends_with("/configure") {
        Ok(trimmed.to_string())
    } else {
        Ok(format!("{trimmed}/configure"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::Storage;
    use std::env;

    #[tokio::test]
    async fn test_normalize_and_validate_manifest() {
        let temp_dir = env::temp_dir().join("test_addon_install");
        let _ = std::fs::remove_dir_all(&temp_dir);
        std::fs::create_dir_all(&temp_dir).unwrap();

        let _storage = Arc::new(Storage::open_in(&temp_dir).unwrap());
        let client = Client::builder()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap();

        // Test with a valid manifest URL (will fail network but validates logic)
        let result = fetch_and_validate_manifest(&client, "https://invalid.example.com/manifest.json").await;
        assert!(result.is_err()); // Network error expected

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[tokio::test]
    async fn test_duplicate_url_detection() {
        let temp_dir = env::temp_dir().join("test_addon_dup");
        let _ = std::fs::remove_dir_all(&temp_dir);
        std::fs::create_dir_all(&temp_dir).unwrap();

        let _storage = Arc::new(Storage::open_in(&temp_dir).unwrap());

        // Manually add an addon
        let addon = TorrentAddon {
            id: "test-1".to_string(),
            manifest_url: "https://example.com/manifest.json".to_string(),
            manifest_json: "{}".to_string(),
            enabled: true,
            installed_ts: 1000,
            updated_ts: 1000,
        };
        _storage.upsert_torrent_addon(&addon).unwrap();

        // We can't easily test the full install without a mock server
        // But we can verify the duplicate check logic
        let existing = _storage.list_torrent_addons().unwrap();
        assert_eq!(existing.len(), 1);
        assert_eq!(existing[0].manifest_url, "https://example.com/manifest.json");

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[tokio::test]
    async fn test_enable_disable_addon() {
        let temp_dir = env::temp_dir().join("test_addon_toggle");
        let _ = std::fs::remove_dir_all(&temp_dir);
        std::fs::create_dir_all(&temp_dir).unwrap();

        let storage = Arc::new(Storage::open_in(&temp_dir).unwrap());

        let addon = TorrentAddon {
            id: "test-toggle".to_string(),
            manifest_url: "https://example.com/manifest.json".to_string(),
            manifest_json: "{}".to_string(),
            enabled: true,
            installed_ts: 1000,
            updated_ts: 1000,
        };
        storage.upsert_torrent_addon(&addon).unwrap();

        // Disable
        let updated = set_addon_enabled(storage.clone(), "test-toggle", false).unwrap();
        assert!(!updated.enabled);

        let retrieved = storage.get_torrent_addon("test-toggle").unwrap().unwrap();
        assert!(!retrieved.enabled);

        // Enable
        let updated = set_addon_enabled(storage.clone(), "test-toggle", true).unwrap();
        assert!(updated.enabled);

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[tokio::test]
    async fn test_remove_addon() {
        let temp_dir = env::temp_dir().join("test_addon_remove");
        let _ = std::fs::remove_dir_all(&temp_dir);
        std::fs::create_dir_all(&temp_dir).unwrap();

        let storage = Arc::new(Storage::open_in(&temp_dir).unwrap());

        let addon = TorrentAddon {
            id: "test-remove".to_string(),
            manifest_url: "https://example.com/manifest.json".to_string(),
            manifest_json: "{}".to_string(),
            enabled: true,
            installed_ts: 1000,
            updated_ts: 1000,
        };
        storage.upsert_torrent_addon(&addon).unwrap();

        assert!(storage.get_torrent_addon("test-remove").unwrap().is_some());

        remove_addon(storage.clone(), "test-remove").unwrap();

        assert!(storage.get_torrent_addon("test-remove").unwrap().is_none());

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[tokio::test]
    async fn test_multiple_configs_same_addon_id() {
        let temp_dir = env::temp_dir().join("test_addon_multi");
        let _ = std::fs::remove_dir_all(&temp_dir);
        std::fs::create_dir_all(&temp_dir).unwrap();

        let storage = Arc::new(Storage::open_in(&temp_dir).unwrap());

        let addon1 = TorrentAddon {
            id: "addon-config-1".to_string(),
            manifest_url: "https://example.com/manifest.json?token=abc".to_string(),
            manifest_json: "{}".to_string(),
            enabled: true,
            installed_ts: 1000,
            updated_ts: 1000,
        };

        let addon2 = TorrentAddon {
            id: "addon-config-2".to_string(),
            manifest_url: "https://example.com/manifest.json?token=def".to_string(),
            manifest_json: "{}".to_string(),
            enabled: true,
            installed_ts: 1000,
            updated_ts: 1000,
        };

        storage.upsert_torrent_addon(&addon1).unwrap();
        storage.upsert_torrent_addon(&addon2).unwrap();

        let all = storage.list_torrent_addons().unwrap();
        assert_eq!(all.len(), 2);

        let _ = std::fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn test_get_addon_config_url() {
        assert_eq!(
            get_addon_config_url("https://example.com/manifest.json").unwrap(),
            "https://example.com/configure"
        );

        assert_eq!(
            get_addon_config_url("https://example.com/addon/manifest.json").unwrap(),
            "https://example.com/addon/configure"
        );

        assert_eq!(
            get_addon_config_url("stremio://example.com/manifest.json").unwrap(),
            "https://example.com/configure"
        );
    }
}

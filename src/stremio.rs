use anyhow::{Context, Result};
use crate::models::{TorrentAddon};
use crate::storage::Storage;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;
use tokio::task::JoinSet;
use url::Url;

const STREMIO_PROTOCOL: &str = "stremio://";
const HTTPS_PROTOCOL: &str = "https://";

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Manifest {
    pub id: String,
    pub version: String,
    pub name: String,
    pub description: Option<String>,
    #[serde(default, deserialize_with = "deserialize_resources")]
    pub resources: Vec<Resource>,
    #[serde(default)]
    pub types: Vec<String>,
    #[serde(default, rename = "idPrefixes")]
    pub id_prefixes: Option<Vec<String>>,
    #[serde(default)]
    pub catalogs: Vec<Catalog>,
    #[serde(default, rename = "behaviorHints")]
    pub behavior_hints: Option<BehaviorHints>,
}

fn deserialize_resources<'de, D>(deserializer: D) -> Result<Vec<Resource>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let values = Vec::<ResourceValue>::deserialize(deserializer)?;
    Ok(values.into_iter().map(|v| v.to_resource()).collect())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Resource {
    pub name: String,
    #[serde(default)]
    pub types: Vec<String>,
    #[serde(default, rename = "idPrefixes")]
    pub id_prefixes: Option<Vec<String>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Catalog {
    #[serde(rename = "type")]
    pub catalog_type: String,
    pub id: String,
    pub name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BehaviorHints {
    #[serde(default, rename = "adult")]
    pub adult: bool,
    #[serde(default, rename = "p2p")]
    pub p2p: bool,
    #[serde(default, rename = "configurable")]
    pub configurable: bool,
    #[serde(default, rename = "configurationRequired")]
    pub configuration_required: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ResourceValue {
    String(String),
    Object(Resource),
}

impl ResourceValue {
    pub fn to_resource(&self) -> Resource {
        match self {
            ResourceValue::String(s) => Resource {
                name: s.clone(),
                types: Vec::new(),
                id_prefixes: None,
            },
            ResourceValue::Object(r) => r.clone(),
        }
    }
}

impl Manifest {
    pub fn parse(json: &str) -> Result<Self> {
        serde_json::from_str(json).context("Failed to parse manifest JSON")
    }

    #[allow(dead_code)]
    pub fn supports_type(&self, media_type: &str) -> bool {
        if self.types.is_empty() {
            return true;
        }
        self.types.iter().any(|t| t == media_type)
    }

    #[allow(dead_code)]
    pub fn supports_id_prefix(&self, id: &str) -> bool {
        match &self.id_prefixes {
            None => true,
            Some(prefixes) => prefixes.iter().any(|p| id.starts_with(p)),
        }
    }

    #[allow(dead_code)]
    pub fn has_resource(&self, name: &str) -> bool {
        self.resources.iter().any(|r| r.name == name)
    }

    #[allow(dead_code)]
    pub fn get_resource(&self, name: &str) -> Option<&Resource> {
        self.resources.iter().find(|r| r.name == name)
    }

    #[allow(dead_code)]
    pub fn resource_supports_type(&self, resource_name: &str, media_type: &str) -> bool {
        let Some(resource) = self.get_resource(resource_name) else {
            return false;
        };

        if !resource.types.is_empty() {
            return resource.types.iter().any(|t| t == media_type);
        }

        self.supports_type(media_type)
    }

    #[allow(dead_code)]
    pub fn resource_supports_id_prefix(&self, resource_name: &str, id: &str) -> bool {
        let Some(resource) = self.get_resource(resource_name) else {
            return false;
        };

        match &resource.id_prefixes {
            Some(prefixes) => prefixes.iter().any(|p| id.starts_with(p)),
            None => self.supports_id_prefix(id),
        }
    }

    pub fn requires_configuration(&self) -> bool {
        self.behavior_hints
            .as_ref()
            .map(|h| h.configuration_required)
            .unwrap_or(false)
    }

    pub fn is_configurable(&self) -> bool {
        self.behavior_hints
            .as_ref()
            .map(|h| h.configurable)
            .unwrap_or(false)
    }

    pub fn has_adult_content(&self) -> bool {
        self.behavior_hints
            .as_ref()
            .map(|h| h.adult)
            .unwrap_or(false)
    }

    pub fn is_p2p(&self) -> bool {
        self.behavior_hints
            .as_ref()
            .map(|h| h.p2p)
            .unwrap_or(false)
    }
}

pub fn normalize_url(input: &str) -> Result<Url> {
    let trimmed = input.trim();

    if trimmed.starts_with(STREMIO_PROTOCOL) {
        let https_url = format!("{HTTPS_PROTOCOL}{}", &trimmed[STREMIO_PROTOCOL.len()..]);
        Url::parse(&https_url).context("Invalid stremio:// URL after normalization")
    } else {
        Url::parse(trimmed).context("Invalid URL")
    }
}

#[allow(dead_code)]
pub fn build_resource_url(manifest_url: &Url, resource: &str, media_type: &str, id: &str) -> Result<Url> {
    let mut url = manifest_url.clone();

    {
        let mut path_segments = url
            .path_segments_mut()
            .map_err(|_| anyhow::anyhow!("Invalid URL for path manipulation"))?;

        path_segments.pop();
        path_segments.push(resource);
        path_segments.push(media_type);
        path_segments.push(id);
    }

    Ok(url)
}

// T02: Stream response parsing

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StreamResponse {
    pub streams: Vec<Stream>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Stream {
    pub name: Option<String>,
    #[serde(default)]
    pub title: Option<String>,
    pub description: Option<String>,
    pub url: Option<String>,
    #[serde(default, rename = "infoHash")]
    pub info_hash: Option<String>,
    #[serde(default, rename = "fileIdx")]
    pub file_idx: Option<u32>,
    #[serde(default)]
    pub sources: Vec<String>,
    #[serde(default, rename = "behaviorHints")]
    pub behavior_hints: Option<StreamBehaviorHints>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StreamBehaviorHints {
    #[serde(default, rename = "notWebReady")]
    pub not_web_ready: bool,
    #[serde(default, rename = "bingeGroup")]
    pub binge_group: Option<String>,
    #[serde(default, rename = "proxyHeaders")]
    pub proxy_headers: Option<ProxyHeaders>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProxyHeaders {
    #[serde(default)]
    pub request: HashMap<String, String>,
}

#[derive(Debug, Clone)]
pub enum StreamSource {
    DirectHttp { url: Url },
    #[allow(dead_code)]
    Magnet { info_hash: String, file_idx: Option<u32>, trackers: Vec<String> },
    TorrentV1 { info_hash: String, file_idx: Option<u32>, trackers: Vec<String> },
    TorrentV2 { info_hash: String, file_idx: Option<u32>, trackers: Vec<String> },
    Unsupported { reason: String },
}

#[derive(Debug, Clone)]
pub struct ParsedStream {
    pub name: String,
    pub description: Option<String>,
    pub source: StreamSource,
    pub behavior_hints: Option<StreamBehaviorHints>,
    pub addon_id: Option<String>,
    pub addon_name: Option<String>,
}

impl ParsedStream {
    pub fn dedup_key(&self) -> String {
        match &self.source {
            StreamSource::DirectHttp { url } => format!("http:{}", url.as_str()),
            StreamSource::Magnet { info_hash, file_idx, .. } => {
                format!("magnet:{}:{}", info_hash, file_idx.unwrap_or(u32::MAX))
            }
            StreamSource::TorrentV1 { info_hash, file_idx, .. } => {
                format!("v1:{}:{}", info_hash, file_idx.unwrap_or(u32::MAX))
            }
            StreamSource::TorrentV2 { info_hash, file_idx, .. } => {
                format!("v2:{}:{}", info_hash, file_idx.unwrap_or(u32::MAX))
            }
            StreamSource::Unsupported { reason } => format!("unsupported:{}", reason),
        }
    }

    pub fn is_supported(&self) -> bool {
        !matches!(self.source, StreamSource::Unsupported { .. })
    }
}

pub fn parse_stream_response(json: &str) -> Result<Vec<ParsedStream>> {
    let response: StreamResponse = serde_json::from_str(json)
        .context("Failed to parse stream response JSON")?;

    Ok(response.streams.into_iter().map(parse_single_stream).collect())
}

fn parse_single_stream(stream: Stream) -> ParsedStream {
    let name = stream.name.clone().unwrap_or_else(|| "Unnamed Stream".to_string());
    let description = match (stream.description.clone(), stream.title.clone()) {
        (Some(d), Some(t)) if !d.trim().is_empty() && !t.trim().is_empty() && d != t => {
            Some(format!("{t}\n{d}"))
        }
        (Some(d), _) if !d.trim().is_empty() => Some(d),
        (_, Some(t)) if !t.trim().is_empty() => Some(t),
        _ => None,
    };
    let behavior_hints = stream.behavior_hints.clone();

    let source = if let Some(url_str) = stream.url {
        if url_str.starts_with("magnet:") {
            parse_magnet_url(&url_str)
        } else {
            match Url::parse(&url_str) {
                Ok(url) if url.scheme() == "http" || url.scheme() == "https" => {
                    StreamSource::DirectHttp { url }
                }
                Ok(_) => StreamSource::Unsupported {
                    reason: format!("Unsupported URL scheme in: {}", url_str),
                },
                Err(e) => StreamSource::Unsupported {
                    reason: format!("Invalid URL: {}", e),
                },
            }
        }
    } else if let Some(info_hash) = stream.info_hash {
        let file_idx = stream.file_idx;
        let trackers = stream.sources;

        if is_v1_hash(&info_hash) {
            StreamSource::TorrentV1 { info_hash, file_idx, trackers }
        } else if is_v2_hash(&info_hash) {
            StreamSource::TorrentV2 { info_hash, file_idx, trackers }
        } else {
            StreamSource::Unsupported {
                reason: format!("Invalid info hash format: {}", info_hash),
            }
        }
    } else {
        StreamSource::Unsupported {
            reason: "No URL or infoHash provided".to_string(),
        }
    };

    ParsedStream {
        name,
        description,
        source,
        behavior_hints,
        addon_id: None,
        addon_name: None,
    }
}

fn parse_magnet_url(magnet_str: &str) -> StreamSource {
    let Ok(url) = Url::parse(magnet_str) else {
        return StreamSource::Unsupported {
            reason: format!("Invalid magnet URL: {}", magnet_str),
        };
    };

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

    match info_hash {
        Some(hash) if is_v1_hash(&hash) => StreamSource::TorrentV1 {
            info_hash: hash,
            file_idx: None,
            trackers,
        },
        Some(hash) if is_v2_hash(&hash) => StreamSource::TorrentV2 {
            info_hash: hash,
            file_idx: None,
            trackers,
        },
        Some(hash) => StreamSource::Unsupported {
            reason: format!("Invalid hash in magnet URL: {}", hash),
        },
        None => StreamSource::Unsupported {
            reason: "No xt parameter in magnet URL".to_string(),
        },
    }
}

fn is_v1_hash(hash: &str) -> bool {
    // BTIH: 40 hex chars or 32 base32 chars
    (hash.len() == 40 && hash.chars().all(|c| c.is_ascii_hexdigit()))
        || (hash.len() == 32 && hash.chars().all(|c| c.is_ascii_alphanumeric()))
}

fn is_v2_hash(hash: &str) -> bool {
    // BTMH: 64 hex chars (raw SHA-256) or multihash starting with 1220
    (hash.len() == 64 && hash.chars().all(|c| c.is_ascii_hexdigit()))
        || (hash.starts_with("1220") && hash.len() == 68 && hash.chars().all(|c| c.is_ascii_hexdigit()))
}

#[allow(dead_code)]
pub fn format_media_id(_media_type: &str, imdb_id: &str, season: Option<u32>, episode: Option<u32>) -> String {
    match (season, episode) {
        (Some(s), Some(e)) => format!("{}:{}:{}", imdb_id, s, e),
        _ => imdb_id.to_string(),
    }
}

#[allow(dead_code)]
pub fn parse_media_id(id: &str) -> Option<(String, Option<u32>, Option<u32>)> {
    let parts: Vec<&str> = id.split(':').collect();

    match parts.len() {
        1 if parts[0].starts_with("tt") => Some((parts[0].to_string(), None, None)),
        3 if parts[0].starts_with("tt") => {
            let season = parts[1].parse().ok()?;
            let episode = parts[2].parse().ok()?;
            Some((parts[0].to_string(), Some(season), Some(episode)))
        }
        _ => None,
    }
}

// T16: Concurrent addon stream resolver

pub async fn resolve_streams(
    _storage: Arc<Storage>,
    addons: Vec<TorrentAddon>,
    media_type: &str,
    media_id: &str,
) -> Result<Vec<ParsedStream>> {
    let stremio_type = match media_type {
        "tv" | "series" => "series",
        _ => "movie",
    };

    let client = Client::builder()
        .timeout(Duration::from_secs(15))
        .user_agent("VeloFTP/1.1")
        .build()?;

    let mut tasks = JoinSet::new();

    for addon in addons {
        if !addon.enabled {
            continue;
        }

        let manifest = Manifest::parse(&addon.manifest_json).ok();
        if let Some(ref m) = manifest {
            if !m.resource_supports_type("stream", stremio_type) {
                continue;
            }
            if !m.resource_supports_id_prefix("stream", media_id) {
                continue;
            }
        }

        let addon_name = manifest
            .as_ref()
            .map(|m| m.name.clone())
            .filter(|n| !n.trim().is_empty())
            .unwrap_or_else(|| addon.id.clone());
        let manifest_url = addon.manifest_url.clone();
        let media_id = media_id.to_string();
        let stremio_type = stremio_type.to_string();
        let client = client.clone();

        tasks.spawn(async move {
            let result = fetch_addon_streams(&client, &manifest_url, &stremio_type, &media_id).await;
            (addon.id, addon_name, result)
        });
    }

    let mut all_streams = Vec::new();
    while let Some(res) = tasks.join_next().await {
        match res {
            Ok((addon_id, addon_name, Ok(streams))) => {
                for mut stream in streams {
                    stream.addon_id = Some(addon_id.clone());
                    stream.addon_name = Some(addon_name.clone());
                    all_streams.push(stream);
                }
            }
            Ok((addon_id, addon_name, Err(e))) => {
                all_streams.push(ParsedStream {
                    name: format!("{} (error)", addon_name),
                    description: Some(e.to_string()),
                    source: StreamSource::Unsupported { reason: e.to_string() },
                    behavior_hints: None,
                    addon_id: Some(addon_id),
                    addon_name: Some(addon_name),
                });
            }
            Err(_) => {}
        }
    }

    // Deduplicate by dedup_key, keeping first occurrence
    let mut seen = HashSet::new();
    all_streams.retain(|s| seen.insert(s.dedup_key()));

    // Sort: supported first, quality rank desc, direct/cached boost, seeders desc, addon_name
    all_streams.sort_by(|a, b| {
        b.is_supported()
            .cmp(&a.is_supported())
            .then_with(|| quality_rank(&b.combined_text()).cmp(&quality_rank(&a.combined_text())))
            .then_with(|| b.is_direct_http().cmp(&a.is_direct_http()))
            .then_with(|| b.seeders().cmp(&a.seeders()))
            .then_with(|| a.addon_name.cmp(&b.addon_name))
    });

    Ok(all_streams)
}

async fn fetch_addon_streams(
    client: &Client,
    manifest_url: &str,
    stremio_type: &str,
    media_id: &str,
) -> Result<Vec<ParsedStream>> {
    let parsed_manifest_url = normalize_url(manifest_url)?;
    let resource_id = format!("{media_id}.json");
    let url = build_resource_url(&parsed_manifest_url, "stream", stremio_type, &resource_id)?;

    let mut last_err = None;
    for attempt in 0..2 {
        if attempt > 0 {
            tokio::time::sleep(Duration::from_millis(650)).await;
        }
        match client
            .get(url.as_str())
            .timeout(Duration::from_secs(20))
            .send()
            .await
        {
            Ok(resp) => {
                let status = resp.status();
                if status.is_success() {
                    let json = resp.text().await?;
                    return parse_stream_response(&json);
                }
                let is_transient = matches!(status.as_u16(), 429 | 502 | 503 | 504);
                last_err = Some(anyhow::anyhow!("Addon returned HTTP {}", status));
                if !is_transient {
                    break;
                }
            }
            Err(e) => {
                last_err = Some(anyhow::anyhow!("Addon request failed: {e}"));
                if !e.is_timeout() && !e.is_connect() {
                    break;
                }
            }
        }
    }

    Err(last_err.unwrap_or_else(|| anyhow::anyhow!("Addon request failed")))
}

fn quality_rank(text: &str) -> u8 {
    let n = text.to_lowercase();
    if n.contains("2160p") || n.contains("4k") || n.contains("uhd") || n.contains("remux") {
        5
    } else if n.contains("1080p") || n.contains("bluray") || n.contains("bdrip") {
        4
    } else if n.contains("720p") || n.contains("web-dl") || n.contains("webdl") || n.contains("webrip") {
        3
    } else if n.contains("480p") || n.contains("hdrip") {
        2
    } else if n.contains("sd") || n.contains("dvd") {
        1
    } else {
        0
    }
}

impl ParsedStream {
    pub fn combined_text(&self) -> String {
        match &self.description {
            Some(d) => format!("{} {}", self.name, d),
            None => self.name.clone(),
        }
    }

    pub fn is_direct_http(&self) -> bool {
        matches!(self.source, StreamSource::DirectHttp { .. })
    }

    pub fn is_p2p(&self) -> bool {
        matches!(
            self.source,
            StreamSource::Magnet { .. }
                | StreamSource::TorrentV1 { .. }
                | StreamSource::TorrentV2 { .. }
        )
    }

    pub fn quality_badge(&self) -> String {
        let low = self.combined_text().to_lowercase();
        let res = if low.contains("2160p") || low.contains("4k") || low.contains("uhd") {
            "4K"
        } else if low.contains("1080p") {
            "1080p"
        } else if low.contains("720p") {
            "720p"
        } else if low.contains("480p") {
            "480p"
        } else if low.contains("cam") || low.contains("ts ") {
            "CAM"
        } else {
            ""
        };
        let mut tags = Vec::new();
        if !res.is_empty() {
            tags.push(res);
        }
        if low.contains("remux") {
            tags.push("REMUX");
        } else if low.contains("hdr") || low.contains("dolby vision") || low.contains("dv") {
            tags.push("HDR");
        }
        if tags.is_empty() {
            self.name
                .lines()
                .last()
                .unwrap_or(&self.name)
                .trim()
                .chars()
                .take(16)
                .collect()
        } else {
            tags.join(" ")
        }
    }

    pub fn size_text(&self) -> String {
        let text = self.combined_text();
        let re = regex::Regex::new(r"(?i)(\d+(?:\.\d+)?)\s*(TB|GB|MB)").ok();
        if let Some(re) = re {
            if let Some(cap) = re.captures(&text) {
                return format!("{} {}", &cap[1], cap[2].to_uppercase());
            }
        }
        String::new()
    }

    pub fn size_bytes_estimate(&self) -> u64 {
        let text = self.combined_text();
        let Ok(re) = regex::Regex::new(r"(?i)(\d+(?:\.\d+)?)\s*(TB|GB|MB)") else {
            return 0;
        };
        let Some(cap) = re.captures(&text) else {
            return 0;
        };
        let val: f64 = cap[1].parse().unwrap_or(0.0);
        let mult = match cap[2].to_ascii_uppercase().as_str() {
            "TB" => 1024.0 * 1024.0 * 1024.0 * 1024.0,
            "GB" => 1024.0 * 1024.0 * 1024.0,
            "MB" => 1024.0 * 1024.0,
            _ => 1.0,
        };
        (val * mult) as u64
    }

    pub fn quality_tier(&self) -> &'static str {
        let low = self.combined_text().to_lowercase();
        if low.contains("2160p") || low.contains("4k") || low.contains("uhd") {
            "4K"
        } else if low.contains("1080p") {
            "1080p"
        } else if low.contains("720p") {
            "720p"
        } else if low.contains("480p") {
            "480p"
        } else {
            "Other"
        }
    }

    pub fn quality_score(&self) -> u8 {
        quality_rank(&self.combined_text())
    }

    pub fn seeders(&self) -> u32 {
        let text = self.combined_text();
        // Match common Torrentio / MediaFusion / Comet patterns: "👤 142", "S: 142", "Seeders: 142"
        let patterns = [
            r"👤\s*(\d+)",
            r"(?i)seeders?[:\s]+(\d+)",
            r"(?i)\bS:\s*(\d+)",
        ];
        for pat in patterns {
            if let Ok(re) = regex::Regex::new(pat) {
                if let Some(cap) = re.captures(&text) {
                    if let Ok(n) = cap[1].parse::<u32>() {
                        return n;
                    }
                }
            }
        }
        0
    }

    pub fn display_title(&self) -> String {
        if let Some(ref desc) = self.description {
            if let Some(first) = desc.lines().map(|l| l.trim()).find(|l| !l.is_empty()) {
                return first.to_string();
            }
        }
        self.name.replace('\n', " · ")
    }

    pub fn source_badge(&self) -> String {
        match &self.source {
            StreamSource::DirectHttp { .. } => "Direct".to_string(),
            StreamSource::Magnet { .. }
            | StreamSource::TorrentV1 { .. }
            | StreamSource::TorrentV2 { .. } => "P2P".to_string(),
            StreamSource::Unsupported { .. } => "Unsupported".to_string(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_manifest_parse_string_resources() {
        let json = r#"{
            "id": "test.addon",
            "version": "1.0.0",
            "name": "Test Addon",
            "resources": ["stream"],
            "types": ["movie", "series"]
        }"#;

        let manifest = Manifest::parse(json).unwrap();
        assert_eq!(manifest.id, "test.addon");
        assert_eq!(manifest.version, "1.0.0");
        assert_eq!(manifest.name, "Test Addon");
        assert_eq!(manifest.resources.len(), 1);
        assert_eq!(manifest.resources[0].name, "stream");
        assert!(manifest.supports_type("movie"));
        assert!(manifest.supports_type("series"));
        assert!(!manifest.supports_type("channel"));
    }

    #[test]
    fn test_manifest_parse_object_resources() {
        let json = r#"{
            "id": "test.addon",
            "version": "1.0.0",
            "name": "Test Addon",
            "resources": [
                {
                    "name": "stream",
                    "types": ["movie"],
                    "idPrefixes": ["tt"]
                }
            ],
            "types": ["movie", "series"]
        }"#;

        let manifest = Manifest::parse(json).unwrap();
        assert_eq!(manifest.resources.len(), 1);
        assert_eq!(manifest.resources[0].name, "stream");
        assert!(manifest.resource_supports_type("stream", "movie"));
        assert!(!manifest.resource_supports_type("stream", "series"));
        assert!(manifest.resource_supports_id_prefix("stream", "tt123456"));
        assert!(!manifest.resource_supports_id_prefix("stream", "other123"));
    }

    #[test]
    fn test_manifest_absent_prefixes_means_all() {
        let json = r#"{
            "id": "test.addon",
            "version": "1.0.0",
            "name": "Test Addon",
            "resources": ["stream"],
            "types": ["movie"]
        }"#;

        let manifest = Manifest::parse(json).unwrap();
        assert!(manifest.supports_id_prefix("tt123456"));
        assert!(manifest.supports_id_prefix("anything"));
    }

    #[test]
    fn test_manifest_behavior_hints() {
        let json = r#"{
            "id": "test.addon",
            "version": "1.0.0",
            "name": "Test Addon",
            "resources": ["stream"],
            "behaviorHints": {
                "adult": true,
                "p2p": true,
                "configurable": true,
                "configurationRequired": false
            }
        }"#;

        let manifest = Manifest::parse(json).unwrap();
        assert!(manifest.has_adult_content());
        assert!(manifest.is_p2p());
        assert!(manifest.is_configurable());
        assert!(!manifest.requires_configuration());
    }

    #[test]
    fn test_manifest_empty_types_means_all() {
        let json = r#"{
            "id": "test.addon",
            "version": "1.0.0",
            "name": "Test Addon",
            "resources": ["stream"]
        }"#;

        let manifest = Manifest::parse(json).unwrap();
        assert!(manifest.supports_type("movie"));
        assert!(manifest.supports_type("series"));
        assert!(manifest.supports_type("anything"));
    }

    #[test]
    fn test_normalize_url_http() {
        let url = normalize_url("http://example.com/manifest.json").unwrap();
        assert_eq!(url.scheme(), "http");
        assert_eq!(url.host_str(), Some("example.com"));
    }

    #[test]
    fn test_normalize_url_https() {
        let url = normalize_url("https://example.com/manifest.json").unwrap();
        assert_eq!(url.scheme(), "https");
        assert_eq!(url.host_str(), Some("example.com"));
    }

    #[test]
    fn test_normalize_url_stremio() {
        let url = normalize_url("stremio://example.com/manifest.json").unwrap();
        assert_eq!(url.scheme(), "https");
        assert_eq!(url.host_str(), Some("example.com"));
        assert_eq!(url.path(), "/manifest.json");
    }

    #[test]
    fn test_normalize_url_with_query() {
        let url = normalize_url("https://example.com/manifest.json?token=abc").unwrap();
        assert_eq!(url.query(), Some("token=abc"));
    }

    #[test]
    fn test_normalize_url_invalid() {
        assert!(normalize_url("not a url").is_err());
        assert!(normalize_url("").is_err());
    }

    #[test]
    fn test_build_resource_url() {
        let manifest_url = Url::parse("https://example.com/manifest.json").unwrap();
        let resource_url = build_resource_url(&manifest_url, "stream", "movie", "tt123456").unwrap();
        assert_eq!(resource_url.as_str(), "https://example.com/stream/movie/tt123456");
    }

    #[test]
    fn test_build_resource_url_with_base_path() {
        let manifest_url = Url::parse("https://example.com/addon/manifest.json").unwrap();
        let resource_url = build_resource_url(&manifest_url, "stream", "movie", "tt123456").unwrap();
        assert_eq!(resource_url.as_str(), "https://example.com/addon/stream/movie/tt123456");
    }

    #[test]
    fn test_build_resource_url_preserves_query() {
        let manifest_url = Url::parse("https://example.com/manifest.json?token=abc").unwrap();
        let resource_url = build_resource_url(&manifest_url, "stream", "movie", "tt123456").unwrap();
        assert_eq!(resource_url.query(), Some("token=abc"));
        assert_eq!(resource_url.path(), "/stream/movie/tt123456");
    }

    #[test]
    fn test_resource_value_conversion() {
        let string_val = ResourceValue::String("stream".to_string());
        let resource = string_val.to_resource();
        assert_eq!(resource.name, "stream");
        assert!(resource.types.is_empty());
        assert!(resource.id_prefixes.is_none());

        let object_val = ResourceValue::Object(Resource {
            name: "stream".to_string(),
            types: vec!["movie".to_string()],
            id_prefixes: Some(vec!["tt".to_string()]),
        });
        let resource = object_val.to_resource();
        assert_eq!(resource.name, "stream");
        assert_eq!(resource.types, vec!["movie"]);
        assert_eq!(resource.id_prefixes, Some(vec!["tt".to_string()]));
    }

    // T02 tests

    #[test]
    fn test_parse_direct_http_stream() {
        let json = r#"{
            "streams": [
                {
                    "name": "Direct HD",
                    "url": "https://example.com/video.mp4"
                }
            ]
        }"#;

        let streams = parse_stream_response(json).unwrap();
        assert_eq!(streams.len(), 1);
        assert_eq!(streams[0].name, "Direct HD");
        assert!(matches!(streams[0].source, StreamSource::DirectHttp { .. }));
    }

    #[test]
    fn test_parse_magnet_v1_stream() {
        let json = r#"{
            "streams": [
                {
                    "name": "Torrent V1",
                    "url": "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&tr=http://tracker.com/announce"
                }
            ]
        }"#;

        let streams = parse_stream_response(json).unwrap();
        assert_eq!(streams.len(), 1);
        match &streams[0].source {
            StreamSource::TorrentV1 { info_hash, trackers, .. } => {
                assert_eq!(info_hash, "0123456789abcdef0123456789abcdef01234567");
                assert_eq!(trackers.len(), 1);
                assert!(trackers[0].contains("tracker.com"));
            }
            _ => panic!("Expected TorrentV1"),
        }
    }

    #[test]
    fn test_parse_magnet_v2_stream() {
        let json = r#"{
            "streams": [
                {
                    "name": "Torrent V2",
                    "url": "magnet:?xt=urn:btmh:12200123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
                }
            ]
        }"#;

        let streams = parse_stream_response(json).unwrap();
        assert_eq!(streams.len(), 1);
        match &streams[0].source {
            StreamSource::TorrentV2 { info_hash, .. } => {
                assert!(info_hash.starts_with("1220"));
            }
            _ => panic!("Expected TorrentV2"),
        }
    }

    #[test]
    fn test_parse_info_hash_v1_stream() {
        let json = r#"{
            "streams": [
                {
                    "name": "InfoHash V1",
                    "infoHash": "0123456789abcdef0123456789abcdef01234567",
                    "fileIdx": 0,
                    "sources": ["tracker:http://tracker.com/announce"]
                }
            ]
        }"#;

        let streams = parse_stream_response(json).unwrap();
        assert_eq!(streams.len(), 1);
        match &streams[0].source {
            StreamSource::TorrentV1 { info_hash, file_idx, trackers } => {
                assert_eq!(info_hash, "0123456789abcdef0123456789abcdef01234567");
                assert_eq!(*file_idx, Some(0));
                assert_eq!(trackers.len(), 1);
            }
            _ => panic!("Expected TorrentV1"),
        }
    }

    #[test]
    fn test_parse_info_hash_v2_stream() {
        let json = r#"{
            "streams": [
                {
                    "name": "InfoHash V2",
                    "infoHash": "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
                    "fileIdx": 1
                }
            ]
        }"#;

        let streams = parse_stream_response(json).unwrap();
        assert_eq!(streams.len(), 1);
        match &streams[0].source {
            StreamSource::TorrentV2 { info_hash, file_idx, .. } => {
                assert_eq!(info_hash.len(), 64);
                assert_eq!(*file_idx, Some(1));
            }
            _ => panic!("Expected TorrentV2"),
        }
    }

    #[test]
    fn test_parse_unsupported_stream() {
        let json = r#"{
            "streams": [
                {
                    "name": "Unsupported",
                    "url": "ftp://example.com/file.mp4"
                }
            ]
        }"#;

        let streams = parse_stream_response(json).unwrap();
        assert_eq!(streams.len(), 1);
        assert!(matches!(streams[0].source, StreamSource::Unsupported { .. }));
        assert!(!streams[0].is_supported());
    }

    #[test]
    fn test_parse_stream_no_url_or_hash() {
        let json = r#"{
            "streams": [
                {
                    "name": "Empty"
                }
            ]
        }"#;

        let streams = parse_stream_response(json).unwrap();
        assert_eq!(streams.len(), 1);
        match &streams[0].source {
            StreamSource::Unsupported { reason } => {
                assert!(reason.contains("No URL or infoHash"));
            }
            _ => panic!("Expected Unsupported"),
        }
    }

    #[test]
    fn test_dedup_key_direct() {
        let json = r#"{
            "streams": [
                {
                    "name": "Direct",
                    "url": "https://example.com/video.mp4"
                }
            ]
        }"#;

        let streams = parse_stream_response(json).unwrap();
        let key = streams[0].dedup_key();
        assert!(key.starts_with("http:"));
        assert!(key.contains("example.com"));
    }

    #[test]
    fn test_dedup_key_torrent() {
        let json = r#"{
            "streams": [
                {
                    "name": "Torrent",
                    "infoHash": "0123456789abcdef0123456789abcdef01234567",
                    "fileIdx": 2
                }
            ]
        }"#;

        let streams = parse_stream_response(json).unwrap();
        let key = streams[0].dedup_key();
        assert!(key.starts_with("v1:"));
        assert!(key.contains(":2"));
    }

    #[test]
    fn test_format_media_id_movie() {
        let id = format_media_id("movie", "tt123456", None, None);
        assert_eq!(id, "tt123456");
    }

    #[test]
    fn test_format_media_id_episode() {
        let id = format_media_id("series", "tt123456", Some(1), Some(5));
        assert_eq!(id, "tt123456:1:5");
    }

    #[test]
    fn test_parse_media_id_movie() {
        let (imdb, season, episode) = parse_media_id("tt123456").unwrap();
        assert_eq!(imdb, "tt123456");
        assert_eq!(season, None);
        assert_eq!(episode, None);
    }

    #[test]
    fn test_parse_media_id_episode() {
        let (imdb, season, episode) = parse_media_id("tt123456:2:10").unwrap();
        assert_eq!(imdb, "tt123456");
        assert_eq!(season, Some(2));
        assert_eq!(episode, Some(10));
    }

    #[test]
    fn test_parse_media_id_invalid() {
        assert!(parse_media_id("invalid").is_none());
        assert!(parse_media_id("tt123:abc:def").is_none());
    }

    #[test]
    fn test_stream_behavior_hints() {
        let json = r#"{
            "streams": [
                {
                    "name": "With Hints",
                    "url": "https://example.com/video.mp4",
                    "behaviorHints": {
                        "notWebReady": true,
                        "bingeGroup": "group1"
                    }
                }
            ]
        }"#;

        let streams = parse_stream_response(json).unwrap();
        assert_eq!(streams.len(), 1);
        let hints = streams[0].behavior_hints.as_ref().unwrap();
        assert!(hints.not_web_ready);
        assert_eq!(hints.binge_group, Some("group1".to_string()));
    }

    #[test]
    fn test_proxy_headers() {
        let json = r#"{
            "streams": [
                {
                    "name": "With Headers",
                    "url": "https://example.com/video.mp4",
                    "behaviorHints": {
                        "proxyHeaders": {
                            "request": {
                                "User-Agent": "Custom UA",
                                "Referer": "https://example.com"
                            }
                        }
                    }
                }
            ]
        }"#;

        let streams = parse_stream_response(json).unwrap();
        assert_eq!(streams.len(), 1);
        let hints = streams[0].behavior_hints.as_ref().unwrap();
        let headers = hints.proxy_headers.as_ref().unwrap();
        assert_eq!(headers.request.get("User-Agent"), Some(&"Custom UA".to_string()));
        assert_eq!(headers.request.get("Referer"), Some(&"https://example.com".to_string()));
    }
}

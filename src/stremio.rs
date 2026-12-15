use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use url::Url;

const STREMIO_PROTOCOL: &str = "stremio://";
const HTTPS_PROTOCOL: &str = "https://";

#[derive(Debug, Clone, Serialize, Deserialize)]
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

    pub fn supports_type(&self, media_type: &str) -> bool {
        if self.types.is_empty() {
            return true;
        }
        self.types.iter().any(|t| t == media_type)
    }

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

    pub fn get_resource(&self, name: &str) -> Option<&Resource> {
        self.resources.iter().find(|r| r.name == name)
    }

    pub fn resource_supports_type(&self, resource_name: &str, media_type: &str) -> bool {
        let Some(resource) = self.get_resource(resource_name) else {
            return false;
        };

        if !resource.types.is_empty() {
            return resource.types.iter().any(|t| t == media_type);
        }

        self.supports_type(media_type)
    }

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
}

use super::{MediaSource, RemoteEntry};
use crate::models::ServerConfig;
use anyhow::{anyhow, Context, Result};
use async_trait::async_trait;
use percent_encoding::percent_decode_str;
use reqwest::Client;
use scraper::{Html, Selector};
use std::time::Duration;
use url::Url;

pub struct HttpIndexSource {
    config: ServerConfig,
    client: Client,
    base_url: Url,
}

impl HttpIndexSource {
    pub fn new(config: ServerConfig) -> Result<Self> {
        let raw = config.host_or_url.trim();
        let normalized = if raw.starts_with("http://") || raw.starts_with("https://") {
            raw.to_string()
        } else {
            format!("http://{raw}")
        };
        let with_slash = if normalized.ends_with('/') {
            normalized
        } else {
            format!("{normalized}/")
        };

        let mut base_url = Url::parse(&with_slash)
            .with_context(|| format!("Invalid HTTP server URL: '{}'", config.host_or_url))?;
        if let Some(port) = config.port {
            let _ = base_url.set_port(Some(port));
        }

        let client = Client::builder()
            .timeout(Duration::from_secs(20))
            .user_agent("FTPConnect/0.1")
            .build()?;

        Ok(Self {
            config,
            client,
            base_url,
        })
    }

    fn build_request(&self, url: &str) -> reqwest::RequestBuilder {
        let mut req = self.client.get(url);
        if let Some(user) = self.config.username.as_deref().filter(|s| !s.is_empty()) {
            req = req.basic_auth(user, self.config.password.as_deref());
        }
        req
    }

    fn resolve_dir_url(&self, path: &str) -> Result<Url> {
        if path.starts_with("http://") || path.starts_with("https://") {
            return Ok(Url::parse(path)?);
        }
        let rel = path.trim_start_matches('/');
        if rel.is_empty() {
            Ok(self.base_url.clone())
        } else {
            let dir_rel = if rel.ends_with('/') {
                rel.to_string()
            } else {
                format!("{rel}/")
            };
            Ok(self.base_url.join(&dir_rel)?)
        }
    }
}

#[async_trait]
impl MediaSource for HttpIndexSource {
    async fn test_connection(&self) -> Result<()> {
        let url = self.resolve_dir_url(&self.config.root_path)?;
        let resp = self.build_request(url.as_str()).send().await?;
        if !resp.status().is_success() {
            return Err(anyhow!("HTTP {} from {}", resp.status(), url));
        }
        Ok(())
    }

    async fn list_dir(&self, path: &str) -> Result<Vec<RemoteEntry>> {
        let dir_url = self.resolve_dir_url(path)?;
        let resp = self
            .build_request(dir_url.as_str())
            .send()
            .await
            .with_context(|| format!("HTTP GET failed for {dir_url}"))?;

        if !resp.status().is_success() {
            return Err(anyhow!("HTTP {} for {}", resp.status(), dir_url));
        }

        let html = resp.text().await?;
        let doc = Html::parse_document(&html);
        let selector = Selector::parse("a").unwrap();

        let mut entries = Vec::new();
        let mut seen = std::collections::HashSet::new();

        for el in doc.select(&selector) {
            let Some(href) = el.value().attr("href") else {
                continue;
            };
            let href = href.trim();
            if href.is_empty()
                || href.starts_with('#')
                || href.starts_with('?')
                || href == "../"
                || href == "./"
                || href == "/"
                || href.starts_with("javascript:")
                || href.starts_with("mailto:")
            {
                continue;
            }

            let Ok(resolved) = dir_url.join(href) else {
                continue;
            };

            // Stay within the same host and below the directory we're listing
            if resolved.host_str() != dir_url.host_str() {
                continue;
            }
            if !resolved.path().starts_with(dir_url.path()) || resolved.path() == dir_url.path() {
                continue;
            }

            let is_dir = resolved.path().ends_with('/');
            let decoded_path = percent_decode_str(resolved.path().trim_end_matches('/'))
                .decode_utf8_lossy()
                .to_string();
            let name = decoded_path
                .rsplit('/')
                .next()
                .unwrap_or("")
                .trim()
                .to_string();

            if name.is_empty() || name == "." || name == ".." {
                continue;
            }

            let full_url = resolved.to_string();
            if !seen.insert(full_url.clone()) {
                continue;
            }

            entries.push(RemoteEntry {
                name,
                path: full_url,
                is_dir,
                size_bytes: 0,
            });
        }

        Ok(entries)
    }
}

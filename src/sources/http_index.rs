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
            .user_agent("VeloFTP/0.1")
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

        // Use final URL after redirects, ensuring trailing slash for relative joins
        let mut final_url = resp.url().clone();
        if !final_url.path().ends_with('/') {
            let p = format!("{}/", final_url.path());
            final_url.set_path(&p);
        }

        let html = resp.text().await?;
        Ok(parse_directory_links(&final_url, &html))
    }
}

fn decode_path(path: &str) -> String {
    percent_decode_str(path).decode_utf8_lossy().to_string()
}

fn parse_directory_links(dir_url: &Url, html: &str) -> Vec<RemoteEntry> {
    let doc = Html::parse_document(html);
    let Ok(selector) = Selector::parse("a") else {
        return Vec::new();
    };

    let mut dir_decoded = decode_path(dir_url.path());
    if !dir_decoded.ends_with('/') {
        dir_decoded.push('/');
    }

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

        // Stay on the same host
        if resolved.host_str() != dir_url.host_str() {
            continue;
        }

        // Compare percent-decoded paths so `(1995)` matches `%281995%29`, `[1080p]` matches `%5B1080p%5D`, etc.
        let resolved_decoded = decode_path(resolved.path());
        if !resolved_decoded.starts_with(&dir_decoded) || resolved_decoded == dir_decoded {
            continue;
        }

        let is_dir = resolved.path().ends_with('/');
        let name = resolved_decoded
            .trim_end_matches('/')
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

    entries
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handles_percent_encoded_parentheses_in_directory_urls() {
        let dir_url =
            Url::parse("http://172.16.50.7/DHAKA-FLIX-7/English%20Movies/(1995)/").unwrap();
        let html = r#"
            <html><body>
                <a href="/DHAKA-FLIX-7/English%20Movies/">Parent Directory</a>
                <a href="/DHAKA-FLIX-7/English%20Movies/%281995%29/">Self</a>
                <a href="/DHAKA-FLIX-7/English%20Movies/%281995%29/Jumanji%20%281995%29/">Jumanji (1995)/</a>
                <a href="/DHAKA-FLIX-7/English%20Movies/%281995%29/Toy.Story.1995.1080p.mkv">Toy Story</a>
            </body></html>
        "#;

        let entries = parse_directory_links(&dir_url, html);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].name, "Jumanji (1995)");
        assert!(entries[0].is_dir);
        assert_eq!(entries[1].name, "Toy.Story.1995.1080p.mkv");
        assert!(!entries[1].is_dir);
    }
}

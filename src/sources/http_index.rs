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
            .timeout(Duration::from_secs(30))
            .connect_timeout(Duration::from_secs(12))
            .danger_accept_invalid_certs(true)
            .user_agent("Mozilla/5.0 (compatible; VeloFTP/1.1)")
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
        let mut last_err = None;
        let mut resp_opt = None;

        for attempt in 0..3u32 {
            match self.build_request(dir_url.as_str()).send().await {
                Ok(resp) => {
                    let status = resp.status();
                    if status.is_success() {
                        resp_opt = Some(resp);
                        break;
                    } else if status.is_server_error() || status.as_u16() == 429 {
                        last_err = Some(anyhow!("HTTP {} for {}", status, dir_url));
                    } else {
                        return Err(anyhow!("HTTP {} for {}", status, dir_url));
                    }
                }
                Err(e) => {
                    last_err = Some(anyhow!("HTTP GET failed for {dir_url}: {e}"));
                }
            }
            if attempt < 2 {
                tokio::time::sleep(Duration::from_millis(300 * (attempt as u64 + 1))).await;
            }
        }

        let resp = match resp_opt {
            Some(r) => r,
            None => return Err(last_err.unwrap_or_else(|| anyhow!("HTTP GET failed for {dir_url}"))),
        };

        // Guard against accidentally following a non-directory file link without a trailing slash
        if let Some(ct) = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
        {
            let ct_low = ct.to_ascii_lowercase();
            if !(ct_low.contains("text/html")
                || ct_low.contains("application/xhtml")
                || ct_low.contains("text/plain"))
            {
                return Ok(Vec::new());
            }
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
    let decoded = percent_decode_str(path).decode_utf8_lossy().to_string();
    // Collapse accidental double slashes
    let mut out = String::with_capacity(decoded.len());
    let mut prev_slash = false;
    for ch in decoded.chars() {
        if ch == '/' {
            if !prev_slash {
                out.push(ch);
            }
            prev_slash = true;
        } else {
            out.push(ch);
            prev_slash = false;
        }
    }
    out
}

fn is_known_non_dir_file(name: &str) -> bool {
    let Some(ext) = crate::parser::extension_of(name) else {
        return false;
    };
    crate::parser::is_video_file(name)
        || crate::parser::is_subtitle_file(name)
        || matches!(
            ext.as_str(),
            "jpg"
                | "jpeg"
                | "png"
                | "gif"
                | "webp"
                | "bmp"
                | "ico"
                | "svg"
                | "nfo"
                | "txt"
                | "md"
                | "pdf"
                | "doc"
                | "docx"
                | "zip"
                | "rar"
                | "7z"
                | "tar"
                | "gz"
                | "iso"
                | "exe"
                | "msi"
                | "apk"
                | "dmg"
                | "html"
                | "htm"
                | "css"
                | "js"
                | "json"
                | "xml"
                | "mp3"
                | "flac"
                | "wav"
                | "aac"
                | "ogg"
                | "m4a"
                | "m3u"
                | "m3u8"
                | "sfv"
                | "db"
                | "ini"
                | "log"
                | "idx"
                | "sub"
                | "sup"
                | "torrent"
        )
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
    let dir_decoded_low = dir_decoded.to_ascii_lowercase();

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
            || href == ".."
            || href == "./"
            || href == "."
            || href == "/"
            || href.starts_with("javascript:")
            || href.starts_with("mailto:")
        {
            continue;
        }

        let Ok(resolved) = dir_url.join(href) else {
            continue;
        };

        // Ignore query-only sort links like "?C=N;O=D"
        if resolved.query().is_some() && resolved.path() == dir_url.path() {
            continue;
        }

        // Stay on the same host
        if resolved.host_str() != dir_url.host_str() {
            continue;
        }

        // Compare percent-decoded paths case-insensitively so `(1995)` matches `%281995%29`
        // and Windows/IIS case variants never drop links.
        let resolved_decoded = decode_path(resolved.path());
        let resolved_low = resolved_decoded.to_ascii_lowercase();
        if !resolved_low.starts_with(&dir_decoded_low) || resolved_low == dir_decoded_low {
            continue;
        }

        let link_text: String = el.text().collect::<String>().trim().to_string();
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

        // Detect directories even on servers that omit the trailing '/' (e.g. H5AI, Caddy, custom indexes),
        // without misclassifying files that have unknown extensions (e.g. .opus, .md5, .part).
        let has_file_ext = crate::parser::extension_of(&name)
            .map(|ext| (2..=5).contains(&ext.len()) && ext.chars().all(|c| c.is_ascii_alphanumeric()))
            .unwrap_or(false);
        let is_dir = resolved.path().ends_with('/')
            || link_text.ends_with('/')
            || (!has_file_ext && !is_known_non_dir_file(&name));

        let full_url = if is_dir && !resolved.path().ends_with('/') {
            let mut u = resolved.clone();
            let p = format!("{}/", u.path());
            u.set_path(&p);
            u.to_string()
        } else {
            resolved.to_string()
        };

        if !seen.insert(full_url.to_ascii_lowercase()) {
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

    #[test]
    fn handles_non_trailing_slash_dirs_and_case_variants() {
        let dir_url = Url::parse("http://172.16.50.10/DHAKA-FLIX-10/Anime/").unwrap();
        let html = r#"
            <html><body>
                <a href="/dhaka-flix-10/anime/Demon%20Slayer">Demon Slayer</a>
                <a href="/DHAKA-FLIX-10/Anime/poster.jpg">poster.jpg</a>
                <a href="/DHAKA-FLIX-10/Anime/01.mkv">01.mkv</a>
                <a href="?C=N;O=D">Name</a>
            </body></html>
        "#;
        let entries = parse_directory_links(&dir_url, html);
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].name, "Demon Slayer");
        assert!(entries[0].is_dir);
        assert!(entries[0].path.ends_with('/'));
        assert_eq!(entries[1].name, "poster.jpg");
        assert!(!entries[1].is_dir);
        assert_eq!(entries[2].name, "01.mkv");
        assert!(!entries[2].is_dir);
    }
}

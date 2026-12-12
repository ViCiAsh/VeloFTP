use super::{MediaSource, RemoteEntry};
use crate::models::ServerConfig;
use anyhow::{Context, Result};
use async_trait::async_trait;
use std::str::FromStr;
use suppaftp::list::File as FtpFile;
use suppaftp::types::FileType;
use suppaftp::tokio::AsyncFtpStream;

pub struct FtpSource {
    config: ServerConfig,
}

impl FtpSource {
    pub fn new(config: ServerConfig) -> Self {
        Self { config }
    }

    pub async fn connect(&self) -> Result<AsyncFtpStream> {
        let raw = self.config.host_or_url.trim();
        let with_scheme = if raw.to_ascii_lowercase().starts_with("ftp://") {
            raw.to_string()
        } else {
            format!("ftp://{raw}")
        };
        let (host, embedded_port) = if let Ok(u) = url::Url::parse(&with_scheme) {
            let h = u.host_str().unwrap_or(raw).to_string();
            (h, u.port())
        } else {
            let stripped = raw
                .trim_start_matches("ftp://")
                .trim_start_matches("FTP://")
                .trim_end_matches('/');
            let host_port = stripped.split('/').next().unwrap_or(stripped);
            match host_port.rsplit_once(':') {
                Some((h, p)) => (h.to_string(), p.parse::<u16>().ok()),
                None => (host_port.to_string(), None),
            }
        };
        let port = self.config.port.or(embedded_port).unwrap_or(21);
        let addr = format!("{host}:{port}");

        let mut ftp = tokio::time::timeout(
            std::time::Duration::from_secs(15),
            AsyncFtpStream::connect(&addr),
        )
        .await
        .map_err(|_| anyhow::anyhow!("Timed out connecting to FTP server {addr}"))?
        .with_context(|| format!("Failed to connect to FTP server {addr}"))?;

        let user = self
            .config
            .username
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or("anonymous");
        let pass = self
            .config
            .password
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or("anonymous@ftpconnect.local");

        tokio::time::timeout(std::time::Duration::from_secs(15), ftp.login(user, pass))
            .await
            .map_err(|_| anyhow::anyhow!("FTP login timed out on {addr}"))?
            .with_context(|| format!("FTP login failed for user '{user}' on {addr}"))?;

        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            ftp.transfer_type(FileType::Binary),
        )
        .await
        .map_err(|_| anyhow::anyhow!("FTP TYPE command timed out on {addr}"))??;
        Ok(ftp)
    }
}

#[async_trait]
impl MediaSource for FtpSource {
    async fn test_connection(&self) -> Result<()> {
        let mut ftp = self.connect().await?;
        let root = if self.config.root_path.trim().is_empty() {
            "/"
        } else {
            self.config.root_path.trim()
        };
        ftp.cwd(root)
            .await
            .with_context(|| format!("Failed to CWD to '{root}'"))?;
        let _ = ftp.quit().await;
        Ok(())
    }

    async fn list_dir(&self, path: &str) -> Result<Vec<RemoteEntry>> {
        let target = if path.trim().is_empty() { "/" } else { path };
        let mut last_err = None;
        let mut lines_opt = None;

        for attempt in 0..2u32 {
            match self.connect().await {
                Ok(mut ftp) => {
                    if let Err(e) = tokio::time::timeout(
                        std::time::Duration::from_secs(15),
                        ftp.cwd(target),
                    )
                    .await
                    .map_err(|_| anyhow::anyhow!("FTP CWD timed out for '{target}'"))
                    .and_then(|r| r.with_context(|| format!("FTP CWD failed for '{target}'")))
                    {
                        let _ = ftp.quit().await;
                        return Err(e);
                    }
                    match tokio::time::timeout(
                        std::time::Duration::from_secs(25),
                        ftp.list(None),
                    )
                    .await
                    {
                        Ok(Ok(lines)) => {
                            let _ = ftp.quit().await;
                            lines_opt = Some(lines);
                            break;
                        }
                        Ok(Err(e)) => {
                            let _ = ftp.quit().await;
                            last_err = Some(anyhow::anyhow!("FTP LIST failed for '{target}': {e}"));
                        }
                        Err(_) => {
                            let _ = ftp.quit().await;
                            last_err = Some(anyhow::anyhow!("FTP LIST timed out for '{target}'"));
                        }
                    }
                }
                Err(e) => {
                    last_err = Some(e);
                }
            }
            if attempt == 0 {
                tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            }
        }

        let lines = match lines_opt {
            Some(l) => l,
            None => return Err(last_err.unwrap_or_else(|| anyhow::anyhow!("FTP LIST failed"))),
        };

        let base = target.trim_end_matches('/');
        let mut entries = Vec::new();
        for line in lines {
            let parsed = if let Ok(file) = FtpFile::from_str(&line) {
                let name = file.name().to_string();
                let is_dir = file.is_directory()
                    || (file.is_symlink()
                        && !crate::parser::is_video_file(&name)
                        && !crate::parser::is_subtitle_file(&name));
                Some((name, is_dir, file.size() as u64))
            } else {
                parse_ftp_list_fallback(&line)
            };

            if let Some((name, is_dir, size_bytes)) = parsed {
                if name == "." || name == ".." || name.is_empty() {
                    continue;
                }
                let full_path = if base.is_empty() {
                    format!("/{name}")
                } else {
                    format!("{base}/{name}")
                };
                entries.push(RemoteEntry {
                    name,
                    path: full_path,
                    is_dir,
                    size_bytes,
                });
            }
        }
        Ok(entries)
    }
}

/// Fallback parser for Windows/IIS DOS listings ("01-12-24 03:45PM <DIR> Movies" and
/// "01-12-24 03:45PM 12345678 Movie.mkv") and non-standard Unix `LIST` lines where `suppaftp` fails.
fn parse_ftp_list_fallback(line: &str) -> Option<(String, bool, u64)> {
    let trimmed = line.trim();
    if trimmed.is_empty() || trimmed.starts_with("total ") {
        return None;
    }

    // Windows / IIS DOS format: date time (<DIR> | size) name
    if let Some(dir_idx) = trimmed.find("<DIR>") {
        let name = trimmed[dir_idx + 5..].trim();
        if !name.is_empty() {
            return Some((name.to_string(), true, 0));
        }
    }
    // DOS file format: "01-12-24  03:45PM         12345678 Movie Name.mkv"
    if trimmed.as_bytes().first().map(|b| b.is_ascii_digit()).unwrap_or(false) {
        let bytes = trimmed.as_bytes();
        let mut i = 0usize;
        let mut tok_idx = 0usize;
        let mut size_val: Option<u64> = None;
        let mut name_start: Option<usize> = None;
        while i < bytes.len() {
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if i >= bytes.len() {
                break;
            }
            if tok_idx == 3 {
                name_start = Some(i);
                break;
            }
            let start = i;
            while i < bytes.len() && !bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if tok_idx == 2 {
                size_val = trimmed[start..i].parse::<u64>().ok();
            }
            tok_idx += 1;
        }
        if let (Some(sz), Some(ns)) = (size_val, name_start) {
            let name = trimmed[ns..].trim();
            if !name.is_empty() {
                return Some((name.to_string(), false, sz));
            }
        }
    }

    // Unix format: perms links owner group size month day time_or_year name...
    let first = trimmed.chars().next()?;
    if matches!(first, 'd' | '-' | 'l') {
        let mut tok_count = 0usize;
        let mut size_bytes = 0u64;
        let mut name_start = None;
        let bytes = trimmed.as_bytes();
        let mut i = 0usize;
        while i < bytes.len() {
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if i >= bytes.len() {
                break;
            }
            if tok_count == 8 {
                name_start = Some(i);
                break;
            }
            let start = i;
            while i < bytes.len() && !bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if tok_count == 4 {
                size_bytes = trimmed[start..i].parse::<u64>().unwrap_or(0);
            }
            tok_count += 1;
        }
        if let Some(idx) = name_start {
            let mut name = trimmed[idx..].trim_end().to_string();
            if first == 'l' {
                if let Some((link_name, _target)) = name.split_once(" -> ") {
                    name = link_name.trim().to_string();
                }
            }
            if !name.is_empty() {
                let is_dir = first == 'd'
                    || (first == 'l'
                        && !crate::parser::is_video_file(&name)
                        && !crate::parser::is_subtitle_file(&name));
                return Some((name, is_dir, size_bytes));
            }
        }
    }

    None
}

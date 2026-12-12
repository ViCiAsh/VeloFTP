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
        let raw = self
            .config
            .host_or_url
            .trim()
            .trim_start_matches("ftp://")
            .trim_end_matches('/');
        // Strip any trailing path if someone pasted "host/movies"
        let host_port = raw.split('/').next().unwrap_or(raw);
        let (host, embedded_port) = match host_port.rsplit_once(':') {
            Some((h, p)) => (h, p.parse::<u16>().ok()),
            None => (host_port, None),
        };
        let port = self.config.port.or(embedded_port).unwrap_or(21);
        let addr = format!("{host}:{port}");

        let mut ftp = AsyncFtpStream::connect(&addr)
            .await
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

        ftp.login(user, pass)
            .await
            .with_context(|| format!("FTP login failed for user '{user}' on {addr}"))?;

        ftp.transfer_type(FileType::Binary).await?;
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
                    if let Err(e) = ftp.cwd(target).await {
                        let _ = ftp.quit().await;
                        return Err(e).with_context(|| format!("FTP CWD failed for '{target}'"));
                    }
                    match ftp.list(None).await {
                        Ok(lines) => {
                            let _ = ftp.quit().await;
                            lines_opt = Some(lines);
                            break;
                        }
                        Err(e) => {
                            let _ = ftp.quit().await;
                            last_err = Some(anyhow::anyhow!("FTP LIST failed for '{target}': {e}"));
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

/// Fallback parser for Windows/IIS DOS listings ("01-12-24 03:45PM <DIR> Movies")
/// and non-standard Unix `LIST` lines where `suppaftp`'s strict parser fails.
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

    // Unix format: perms links owner group size month day time_or_year name...
    let first = trimmed.chars().next()?;
    if matches!(first, 'd' | '-' | 'l') {
        let mut parts = trimmed.split_whitespace();
        let _perms = parts.next()?;
        for _ in 0..7 {
            parts.next()?;
        }
        let rest: Vec<&str> = parts.collect();
        if !rest.is_empty() {
            let mut name = rest.join(" ");
            if first == 'l' {
                if let Some((link_name, _target)) = name.split_once(" -> ") {
                    name = link_name.trim().to_string();
                }
            }
            let is_dir = first == 'd'
                || (first == 'l'
                    && !crate::parser::is_video_file(&name)
                    && !crate::parser::is_subtitle_file(&name));
            return Some((name, is_dir, 0));
        }
    }

    None
}

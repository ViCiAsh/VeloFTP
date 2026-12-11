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
        let host = self
            .config
            .host_or_url
            .trim()
            .trim_start_matches("ftp://")
            .trim_end_matches('/');
        let port = self.config.port.unwrap_or(21);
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
        let mut ftp = self.connect().await?;
        let target = if path.trim().is_empty() { "/" } else { path };
        ftp.cwd(target)
            .await
            .with_context(|| format!("FTP CWD failed for '{target}'"))?;

        let lines = ftp.list(None).await.context("FTP LIST failed")?;
        let _ = ftp.quit().await;

        let base = target.trim_end_matches('/');
        let mut entries = Vec::new();
        for line in lines {
            if let Ok(file) = FtpFile::from_str(&line) {
                let name = file.name().to_string();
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
                    is_dir: file.is_directory(),
                    size_bytes: file.size() as u64,
                });
            }
        }
        Ok(entries)
    }
}

use crate::models::ServerConfig;
use crate::sources::{MediaSource, RemoteEntry};
use anyhow::{anyhow, Context, Result};
use async_trait::async_trait;
use std::path::{Path, PathBuf};

pub struct LocalFolderSource {
    base_dir: PathBuf,
}

impl LocalFolderSource {
    pub fn new(config: ServerConfig) -> Result<Self> {
        let base = config.host_or_url.trim();
        if base.is_empty() {
            return Err(anyhow!("Local folder path cannot be empty"));
        }
        Ok(Self {
            base_dir: PathBuf::from(base),
        })
    }

    fn resolve_dir(&self, rel: &str) -> PathBuf {
        let trimmed = rel.trim().trim_start_matches(['/', '\\']);
        if trimmed.is_empty() {
            self.base_dir.clone()
        } else {
            let p = Path::new(trimmed);
            if p.is_absolute() {
                p.to_path_buf()
            } else {
                self.base_dir.join(p)
            }
        }
    }
}

#[async_trait]
impl MediaSource for LocalFolderSource {
    async fn test_connection(&self) -> Result<()> {
        let dir = self.base_dir.clone();
        tokio::task::spawn_blocking(move || {
            if !dir.exists() {
                return Err(anyhow!("Folder does not exist: {}", dir.display()));
            }
            if !dir.is_dir() {
                return Err(anyhow!("Path is not a directory: {}", dir.display()));
            }
            std::fs::read_dir(&dir)
                .with_context(|| format!("Cannot read folder: {}", dir.display()))?;
            Ok(())
        })
        .await?
    }

    async fn list_dir(&self, path: &str) -> Result<Vec<RemoteEntry>> {
        let target = self.resolve_dir(path);
        let base = self.base_dir.clone();
        tokio::task::spawn_blocking(move || {
            let mut entries = Vec::new();
            let rd = std::fs::read_dir(&target)
                .with_context(|| format!("Cannot list directory: {}", target.display()))?;
            for entry in rd.flatten() {
                let Ok(meta) = entry.metadata() else {
                    continue;
                };
                let name = entry.file_name().to_string_lossy().to_string();
                if name.starts_with('.') {
                    continue;
                }
                let full_path = entry.path();
                let rel_path = full_path
                    .strip_prefix(&base)
                    .map(|p| format!("/{}", p.to_string_lossy().replace('\\', "/")))
                    .unwrap_or_else(|_| full_path.to_string_lossy().to_string());
                entries.push(RemoteEntry {
                    name,
                    path: rel_path,
                    is_dir: meta.is_dir(),
                    size_bytes: if meta.is_file() { meta.len() } else { 0 },
                });
            }
            Ok(entries)
        })
        .await?
    }
}

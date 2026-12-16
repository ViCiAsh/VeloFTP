pub mod ftp;
pub mod http_index;
pub mod local;

use crate::models::{ServerConfig, ServerKind};
use anyhow::Result;
use async_trait::async_trait;

#[derive(Debug, Clone)]
pub struct RemoteEntry {
    pub name: String,
    pub path: String,
    pub is_dir: bool,
    pub size_bytes: u64,
}

#[async_trait]
pub trait MediaSource: Send + Sync {
    async fn test_connection(&self) -> Result<()>;
    async fn list_dir(&self, path: &str) -> Result<Vec<RemoteEntry>>;
}

pub fn create_source(config: &ServerConfig) -> Result<Box<dyn MediaSource>> {
    match config.kind {
        ServerKind::Ftp => Ok(Box::new(ftp::FtpSource::new(config.clone()))),
        ServerKind::HttpIndex => Ok(Box::new(http_index::HttpIndexSource::new(config.clone())?)),
        ServerKind::LocalFolder => Ok(Box::new(local::LocalFolderSource::new(config.clone())?)),
    }
}

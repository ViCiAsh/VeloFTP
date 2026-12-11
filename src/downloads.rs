use crate::models::{MediaItem, ServerConfig, ServerKind};
use crate::sources::ftp::FtpSource;
use anyhow::{anyhow, Result};
use futures_util::StreamExt;
use reqwest::Client;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DownloadStatus {
    Downloading,
    Completed,
    Failed(String),
    Cancelled,
}

#[derive(Debug, Clone)]
pub struct DownloadTask {
    pub id: String,
    pub title: String,
    pub file_name: String,
    pub dest_path: PathBuf,
    pub downloaded_bytes: u64,
    pub total_bytes: u64,
    pub status: DownloadStatus,
    pub cancel_flag: Arc<AtomicBool>,
}

#[derive(Clone, Default)]
pub struct DownloadManager {
    tasks: Arc<Mutex<HashMap<String, DownloadTask>>>,
    order: Arc<Mutex<Vec<String>>>,
}

impl DownloadManager {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn list_tasks(&self) -> Vec<DownloadTask> {
        let order = self.order.lock().unwrap();
        let tasks = self.tasks.lock().unwrap();
        order
            .iter()
            .rev()
            .filter_map(|id| tasks.get(id).cloned())
            .collect()
    }

    pub fn cancel(&self, id: &str) {
        if let Some(task) = self.tasks.lock().unwrap().get(id) {
            task.cancel_flag.store(true, Ordering::Relaxed);
        }
    }

    pub fn start_download<F>(
        &self,
        item: MediaItem,
        server: ServerConfig,
        download_dir: PathBuf,
        on_update: F,
    ) where
        F: Fn() + Send + Sync + 'static,
    {
        let id = item.id.clone();
        let cancel_flag = Arc::new(AtomicBool::new(false));
        let safe_name: String = item
            .file_name
            .chars()
            .map(|c| match c {
                '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' => '_',
                _ => c,
            })
            .collect();
        let dest_path = download_dir.join(&safe_name);

        {
            let mut tasks = self.tasks.lock().unwrap();
            let mut order = self.order.lock().unwrap();
            if !tasks.contains_key(&id) {
                order.push(id.clone());
            }
            tasks.insert(
                id.clone(),
                DownloadTask {
                    id: id.clone(),
                    title: item.title.clone(),
                    file_name: safe_name,
                    dest_path: dest_path.clone(),
                    downloaded_bytes: 0,
                    total_bytes: item.size_bytes,
                    status: DownloadStatus::Downloading,
                    cancel_flag: cancel_flag.clone(),
                },
            );
        }
        on_update();

        let tasks_map = self.tasks.clone();
        let cb = Arc::new(on_update);

        tokio::spawn(async move {
            let res = run_download(
                &item,
                &server,
                &dest_path,
                cancel_flag.clone(),
                |downloaded, total| {
                    if let Some(t) = tasks_map.lock().unwrap().get_mut(&id) {
                        t.downloaded_bytes = downloaded;
                        if total > 0 {
                            t.total_bytes = total;
                        }
                    }
                    cb();
                },
            )
            .await;

            let was_cancelled = res.is_err() && cancel_flag.load(Ordering::Relaxed);
            if was_cancelled {
                let _ = tokio::fs::remove_file(&dest_path).await;
            }

            {
                let mut tasks = tasks_map.lock().unwrap();
                if let Some(t) = tasks.get_mut(&id) {
                    t.status = match res {
                        Ok(()) => DownloadStatus::Completed,
                        Err(_) if was_cancelled => DownloadStatus::Cancelled,
                        Err(e) => DownloadStatus::Failed(e.to_string()),
                    };
                }
            }
            cb();
        });
    }
}

async fn run_download<P>(
    item: &MediaItem,
    server: &ServerConfig,
    dest: &Path,
    cancel: Arc<AtomicBool>,
    mut on_progress: P,
) -> Result<()>
where
    P: FnMut(u64, u64),
{
    if let Some(parent) = dest.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }

    let mut file = tokio::fs::File::create(dest).await?;
    let mut downloaded = 0u64;
    let mut last_reported = 0u64;

    match server.kind {
        ServerKind::HttpIndex => {
            let client = Client::new();
            let mut req = client.get(&item.remote_path);
            if let Some(user) = server.username.as_deref().filter(|s| !s.is_empty()) {
                req = req.basic_auth(user, server.password.as_deref());
            }
            let resp = req.send().await?;
            if !resp.status().is_success() {
                return Err(anyhow!("HTTP {}", resp.status()));
            }
            let total = resp.content_length().unwrap_or(item.size_bytes);
            let mut stream = resp.bytes_stream();
            while let Some(chunk) = stream.next().await {
                if cancel.load(Ordering::Relaxed) {
                    return Err(anyhow!("Cancelled"));
                }
                let bytes = chunk?;
                file.write_all(&bytes).await?;
                downloaded += bytes.len() as u64;
                if downloaded - last_reported >= 256 * 1024 {
                    last_reported = downloaded;
                    on_progress(downloaded, total);
                }
            }
            on_progress(downloaded, total);
        }
        ServerKind::Ftp => {
            let ftp_src = FtpSource::new(server.clone());
            let mut ftp = ftp_src.connect().await?;
            let total = match ftp.size(&item.remote_path).await {
                Ok(s) if s > 0 => s as u64,
                _ => item.size_bytes,
            };
            let mut stream = ftp.retr_as_stream(&item.remote_path).await?;
            let mut buf = vec![0u8; 64 * 1024];
            loop {
                if cancel.load(Ordering::Relaxed) {
                    return Err(anyhow!("Cancelled"));
                }
                let n = stream.read(&mut buf).await?;
                if n == 0 {
                    break;
                }
                file.write_all(&buf[..n]).await?;
                downloaded += n as u64;
                if downloaded - last_reported >= 256 * 1024 {
                    last_reported = downloaded;
                    on_progress(downloaded, total);
                }
            }
            on_progress(downloaded, total);
        }
    }

    file.flush().await?;
    Ok(())
}

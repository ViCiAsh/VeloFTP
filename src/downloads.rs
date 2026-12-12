use crate::models::{MediaItem, ServerConfig, ServerKind};
use crate::sources::ftp::FtpSource;
use anyhow::{anyhow, Result};
use futures_util::StreamExt;
use reqwest::{header, Client};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::Semaphore;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DownloadStatus {
    Queued,
    Downloading,
    Paused,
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
    pub speed_bps: u64,
    pub status: DownloadStatus,
    pub cancel_flag: Arc<AtomicBool>,
    pub pause_flag: Arc<AtomicBool>,
    pub item: MediaItem,
    pub server: ServerConfig,
    pub can_retry: bool,
}

#[derive(Clone)]
pub struct DownloadManager {
    tasks: Arc<Mutex<HashMap<String, DownloadTask>>>,
    order: Arc<Mutex<Vec<String>>>,
    semaphore: Arc<Semaphore>,
    speed_limit_mbps: Arc<AtomicU64>,
}

impl Default for DownloadManager {
    fn default() -> Self {
        Self::new()
    }
}

impl DownloadManager {
    pub fn new() -> Self {
        Self {
            tasks: Arc::new(Mutex::new(HashMap::new())),
            order: Arc::new(Mutex::new(Vec::new())),
            semaphore: Arc::new(Semaphore::new(2)), // Max 2 concurrent downloads
            speed_limit_mbps: Arc::new(AtomicU64::new(0)), // 0 = Unlimited
        }
    }

    pub fn set_speed_limit_mbps(&self, mbps: u64) {
        self.speed_limit_mbps.store(mbps, Ordering::Relaxed);
    }

    pub fn list_tasks(&self) -> Vec<DownloadTask> {
        let order = self.order.lock().unwrap_or_else(|e| e.into_inner());
        let tasks = self.tasks.lock().unwrap_or_else(|e| e.into_inner());
        order
            .iter()
            .rev()
            .filter_map(|id| tasks.get(id).cloned())
            .collect()
    }

    pub fn cancel(&self, id: &str) {
        let mut remove_path: Option<PathBuf> = None;
        if let Some(task) = self.tasks.lock().unwrap_or_else(|e| e.into_inner()).get_mut(id) {
            task.cancel_flag.store(true, Ordering::Relaxed);
            task.pause_flag.store(false, Ordering::Relaxed);
            match task.status {
                DownloadStatus::Queued | DownloadStatus::Paused | DownloadStatus::Failed(_) => {
                    task.status = DownloadStatus::Cancelled;
                    remove_path = Some(task.dest_path.clone());
                }
                _ => {}
            }
        }
        if let Some(p) = remove_path {
            let _ = std::fs::remove_file(p);
        }
    }

    pub fn pause(&self, id: &str) {
        if let Some(task) = self.tasks.lock().unwrap_or_else(|e| e.into_inner()).get_mut(id) {
            task.pause_flag.store(true, Ordering::Relaxed);
            task.speed_bps = 0;
            if task.status == DownloadStatus::Queued {
                task.status = DownloadStatus::Paused;
            }
        }
    }

    pub fn pause_all(&self) {
        let mut tasks = self.tasks.lock().unwrap_or_else(|e| e.into_inner());
        for task in tasks.values_mut() {
            if matches!(task.status, DownloadStatus::Downloading | DownloadStatus::Queued) {
                task.pause_flag.store(true, Ordering::Relaxed);
                task.speed_bps = 0;
                if task.status == DownloadStatus::Queued {
                    task.status = DownloadStatus::Paused;
                }
            }
        }
    }

    pub fn resume_all<F>(&self, on_update: F)
    where
        F: Fn() + Send + Sync + 'static,
    {
        let paused_ids: Vec<String> = {
            let tasks = self.tasks.lock().unwrap_or_else(|e| e.into_inner());
            tasks
                .values()
                .filter(|t| t.can_retry && t.status == DownloadStatus::Paused)
                .map(|t| t.id.clone())
                .collect()
        };
        let cb = Arc::new(on_update);
        for id in paused_ids {
            let cb_c = cb.clone();
            self.resume(&id, move || cb_c());
        }
    }

    pub fn remove_entry(&self, id: &str) {
        let mut tasks = self.tasks.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(t) = tasks.remove(id) {
            t.cancel_flag.store(true, Ordering::Relaxed);
        }
        drop(tasks);
        let mut order = self.order.lock().unwrap_or_else(|e| e.into_inner());
        order.retain(|x| x != id);
    }

    pub fn delete_file_and_remove(&self, id: &str) -> Result<()> {
        let dest = {
            let mut tasks = self.tasks.lock().unwrap_or_else(|e| e.into_inner());
            let dest = tasks.get(id).map(|t| {
                t.cancel_flag.store(true, Ordering::Relaxed);
                t.dest_path.clone()
            });
            tasks.remove(id);
            dest
        };
        {
            let mut order = self.order.lock().unwrap_or_else(|e| e.into_inner());
            order.retain(|x| x != id);
        }
        if let Some(path) = dest {
            if path.exists() {
                std::fs::remove_file(&path)?;
            }
        }
        Ok(())
    }

    pub fn clear_finished(&self) {
        let mut tasks = self.tasks.lock().unwrap_or_else(|e| e.into_inner());
        let finished_ids: Vec<String> = tasks
            .values()
            .filter(|t| {
                matches!(
                    t.status,
                    DownloadStatus::Completed
                        | DownloadStatus::Cancelled
                        | DownloadStatus::Failed(_)
                )
            })
            .map(|t| t.id.clone())
            .collect();
        for id in &finished_ids {
            tasks.remove(id);
        }
        drop(tasks);
        let mut order = self.order.lock().unwrap_or_else(|e| e.into_inner());
        order.retain(|id| !finished_ids.contains(id));
    }

    /// Scans the configured download folder on startup so previously downloaded
    /// offline videos appear in the Downloads tab across restarts.
    pub fn load_existing_folder(&self, download_dir: &Path) {
        let Ok(entries) = std::fs::read_dir(download_dir) else {
            return;
        };
        const VIDEO_EXTS: &[&str] = &[
            "mp4", "mkv", "avi", "mov", "webm", "m4v", "ts", "wmv", "flv", "mpg", "mpeg",
        ];

        let mut found: Vec<(std::time::SystemTime, PathBuf, String, u64)> = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let ext = path
                .extension()
                .and_then(|e| e.to_str())
                .map(|s| s.to_lowercase())
                .unwrap_or_default();
            if !VIDEO_EXTS.contains(&ext.as_str()) {
                continue;
            }
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if meta.len() == 0 {
                continue;
            }
            let file_name = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("video")
                .to_string();
            let modified = meta
                .modified()
                .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
            found.push((modified, path, file_name, meta.len()));
        }
        // Oldest first so newest ends up at the top when list_tasks() reverses order
        found.sort_by_key(|(m, _, _, _)| *m);

        let mut tasks = self.tasks.lock().unwrap_or_else(|e| e.into_inner());
        let mut order = self.order.lock().unwrap_or_else(|e| e.into_inner());

        for (_, path, file_name, size) in found {
            let id = format!("local:{file_name}");
            if tasks.contains_key(&id)
                || tasks.values().any(|t| t.dest_path == path)
            {
                continue;
            }
            let title = path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or(&file_name)
                .replace('.', " ");
            let dummy_item = MediaItem {
                id: id.clone(),
                server_id: String::new(),
                server_name: "Offline".to_string(),
                remote_path: String::new(),
                file_name: file_name.clone(),
                size_bytes: size,
                extension: path
                    .extension()
                    .and_then(|e| e.to_str())
                    .unwrap_or("")
                    .to_string(),
                kind: crate::models::MediaKind::Movie,
                category: crate::models::MediaCategory::Auto,
                title: title.clone(),
                year: None,
                season: None,
                episode: None,
                quality: None,
                tmdb_key: None,
                sidecar_subtitle_path: None,
                added_ts: 0,
            };
            let dummy_server = ServerConfig {
                id: String::new(),
                name: "Offline".to_string(),
                kind: ServerKind::HttpIndex,
                host_or_url: String::new(),
                port: None,
                username: None,
                password: None,
                root_path: "/".to_string(),
                exclude_folders: String::new(),
                enabled: false,
                last_indexed_ts: None,
                item_count: 0,
            };
            order.push(id.clone());
            tasks.insert(
                id.clone(),
                DownloadTask {
                    id,
                    title,
                    file_name,
                    dest_path: path,
                    downloaded_bytes: size,
                    total_bytes: size,
                    speed_bps: 0,
                    status: DownloadStatus::Completed,
                    cancel_flag: Arc::new(AtomicBool::new(false)),
                    pause_flag: Arc::new(AtomicBool::new(false)),
                    item: dummy_item,
                    server: dummy_server,
                    can_retry: false,
                },
            );
        }
    }

    pub fn resume<F>(&self, id: &str, on_update: F)
    where
        F: Fn() + Send + Sync + 'static,
    {
        let maybe = {
            let mut tasks = self.tasks.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(t) = tasks.get_mut(id) {
                if !t.can_retry {
                    None
                } else {
                    t.pause_flag.store(false, Ordering::Relaxed);
                    t.cancel_flag.store(false, Ordering::Relaxed);
                    t.speed_bps = 0;
                    t.status = DownloadStatus::Queued;
                    Some((
                        t.item.clone(),
                        t.server.clone(),
                        t.dest_path.clone(),
                        t.cancel_flag.clone(),
                        t.pause_flag.clone(),
                    ))
                }
            } else {
                None
            }
        };

        if let Some((item, server, dest_path, cancel_flag, pause_flag)) = maybe {
            on_update();
            self.spawn_worker(
                id.to_string(),
                item,
                server,
                dest_path,
                cancel_flag,
                pause_flag,
                Arc::new(on_update),
            );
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
        let pause_flag = Arc::new(AtomicBool::new(false));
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
            let mut tasks = self.tasks.lock().unwrap_or_else(|e| e.into_inner());
            let mut order = self.order.lock().unwrap_or_else(|e| e.into_inner());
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
                    speed_bps: 0,
                    status: DownloadStatus::Queued,
                    cancel_flag: cancel_flag.clone(),
                    pause_flag: pause_flag.clone(),
                    item: item.clone(),
                    server: server.clone(),
                    can_retry: true,
                },
            );
        }
        let cb = Arc::new(on_update);
        cb();

        self.spawn_worker(id, item, server, dest_path, cancel_flag, pause_flag, cb);
    }

    #[allow(clippy::too_many_arguments)]
    fn spawn_worker(
        &self,
        id: String,
        item: MediaItem,
        server: ServerConfig,
        dest_path: PathBuf,
        cancel_flag: Arc<AtomicBool>,
        pause_flag: Arc<AtomicBool>,
        cb: Arc<dyn Fn() + Send + Sync>,
    ) {
        let tasks_map = self.tasks.clone();
        let sem = self.semaphore.clone();
        let limit_ref = self.speed_limit_mbps.clone();

        tokio::spawn(async move {
            let _permit = match sem.acquire_owned().await {
                Ok(p) => p,
                Err(_) => return,
            };

            if cancel_flag.load(Ordering::Relaxed) {
                let mut tasks = tasks_map.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(t) = tasks.get_mut(&id) {
                    t.status = DownloadStatus::Cancelled;
                }
                drop(tasks);
                cb();
                return;
            }

            if pause_flag.load(Ordering::Relaxed) {
                let mut tasks = tasks_map.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(t) = tasks.get_mut(&id) {
                    t.status = DownloadStatus::Paused;
                }
                drop(tasks);
                cb();
                return;
            }

            {
                let mut tasks = tasks_map.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(t) = tasks.get_mut(&id) {
                    t.status = DownloadStatus::Downloading;
                }
            }
            cb();

            let res = run_download(
                &item,
                &server,
                &dest_path,
                cancel_flag.clone(),
                pause_flag.clone(),
                limit_ref,
                |downloaded, total, speed_bps| {
                    if let Some(t) = tasks_map.lock().unwrap_or_else(|e| e.into_inner()).get_mut(&id) {
                        t.downloaded_bytes = downloaded;
                        t.speed_bps = speed_bps;
                        if total > 0 {
                            t.total_bytes = total;
                        }
                    }
                    cb();
                },
            )
            .await;

            let was_cancelled = res.is_err() && cancel_flag.load(Ordering::Relaxed);
            let was_paused = res.is_err() && pause_flag.load(Ordering::Relaxed) && !was_cancelled;
            if was_cancelled {
                let _ = tokio::fs::remove_file(&dest_path).await;
            }

            {
                let mut tasks = tasks_map.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(t) = tasks.get_mut(&id) {
                    t.speed_bps = 0;
                    t.status = match res {
                        Ok(()) => DownloadStatus::Completed,
                        Err(_) if was_cancelled => DownloadStatus::Cancelled,
                        Err(_) if was_paused => DownloadStatus::Paused,
                        Err(e) => DownloadStatus::Failed(e.to_string()),
                    };
                }
            }
            cb();
        });
    }
}

pub fn open_in_file_manager(path: &Path) {
    let dir = if path.is_dir() || path.extension().is_none() {
        path
    } else {
        path.parent().unwrap_or(path)
    };
    let _ = std::fs::create_dir_all(dir);

    #[cfg(target_os = "windows")]
    {
        let _ = std::process::Command::new("explorer").arg(dir).spawn();
    }
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("open").arg(dir).spawn();
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let _ = std::process::Command::new("xdg-open").arg(dir).spawn();
    }
}

async fn run_download<P>(
    item: &MediaItem,
    server: &ServerConfig,
    dest: &Path,
    cancel: Arc<AtomicBool>,
    pause: Arc<AtomicBool>,
    speed_limit_mbps: Arc<AtomicU64>,
    mut on_progress: P,
) -> Result<()>
where
    P: FnMut(u64, u64, u64),
{
    let mut throttle_window = Instant::now();
    let mut throttle_bytes: u64 = 0;
    if let Some(parent) = dest.parent() {
        tokio::fs::create_dir_all(parent).await?;
    }

    let existing_len = tokio::fs::metadata(dest)
        .await
        .map(|m| m.len())
        .unwrap_or(0);

    let mut downloaded = existing_len;
    let mut last_report_bytes = existing_len;
    let mut last_report_at = Instant::now();

    match server.kind {
        ServerKind::HttpIndex => {
            let client = Client::new();
            let mut req = client.get(&item.remote_path);
            if let Some(user) = server.username.as_deref().filter(|s| !s.is_empty()) {
                req = req.basic_auth(user, server.password.as_deref());
            }
            if existing_len > 0 {
                req = req.header(header::RANGE, format!("bytes={existing_len}-"));
            }
            let resp = req.send().await?;
            if !resp.status().is_success() {
                return Err(anyhow!("HTTP {}", resp.status()));
            }

            let is_resumed = resp.status() == reqwest::StatusCode::PARTIAL_CONTENT;
            let mut file = if is_resumed {
                tokio::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(dest)
                    .await?
            } else {
                downloaded = 0;
                last_report_bytes = 0;
                tokio::fs::File::create(dest).await?
            };

            let total = if is_resumed {
                resp.content_length()
                    .map(|l| l + existing_len)
                    .unwrap_or(item.size_bytes)
            } else {
                resp.content_length().unwrap_or(item.size_bytes)
            };

            let mut stream = resp.bytes_stream();
            while let Some(chunk) = stream.next().await {
                if cancel.load(Ordering::Relaxed) {
                    return Err(anyhow!("Cancelled"));
                }
                if pause.load(Ordering::Relaxed) {
                    file.flush().await?;
                    return Err(anyhow!("Paused"));
                }
                let bytes = chunk?;
                file.write_all(&bytes).await?;
                downloaded += bytes.len() as u64;
                throttle_download(bytes.len() as u64, &speed_limit_mbps, &mut throttle_window, &mut throttle_bytes).await;
                let elapsed = last_report_at.elapsed();
                if elapsed >= Duration::from_millis(250) {
                    let delta = downloaded.saturating_sub(last_report_bytes);
                    let bps = ((delta as f64) / elapsed.as_secs_f64().max(0.001)) as u64;
                    last_report_bytes = downloaded;
                    last_report_at = Instant::now();
                    on_progress(downloaded, total, bps);
                }
            }
            file.flush().await?;
            on_progress(downloaded, total, 0);
        }
        ServerKind::Ftp => {
            let ftp_src = FtpSource::new(server.clone());
            let mut ftp = ftp_src.connect().await?;
            let total = match ftp.size(&item.remote_path).await {
                Ok(s) if s > 0 => s as u64,
                _ => item.size_bytes,
            };

            let resumed = existing_len > 0 && ftp.resume_transfer(existing_len as usize).await.is_ok();
            let mut file = if resumed {
                tokio::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(dest)
                    .await?
            } else {
                downloaded = 0;
                last_report_bytes = 0;
                tokio::fs::File::create(dest).await?
            };

            let mut stream = ftp.retr_as_stream(&item.remote_path).await?;
            let mut buf = vec![0u8; 64 * 1024];
            loop {
                if cancel.load(Ordering::Relaxed) {
                    return Err(anyhow!("Cancelled"));
                }
                if pause.load(Ordering::Relaxed) {
                    file.flush().await?;
                    return Err(anyhow!("Paused"));
                }
                let n = stream.read(&mut buf).await?;
                if n == 0 {
                    break;
                }
                file.write_all(&buf[..n]).await?;
                downloaded += n as u64;
                throttle_download(n as u64, &speed_limit_mbps, &mut throttle_window, &mut throttle_bytes).await;
                let elapsed = last_report_at.elapsed();
                if elapsed >= Duration::from_millis(250) {
                    let delta = downloaded.saturating_sub(last_report_bytes);
                    let bps = ((delta as f64) / elapsed.as_secs_f64().max(0.001)) as u64;
                    last_report_bytes = downloaded;
                    last_report_at = Instant::now();
                    on_progress(downloaded, total, bps);
                }
            }
            file.flush().await?;
            on_progress(downloaded, total, 0);
        }
    }

    Ok(())
}

async fn throttle_download(
    chunk_len: u64,
    limit_mbps: &Arc<AtomicU64>,
    window_start: &mut Instant,
    window_bytes: &mut u64,
) {
    let mbps = limit_mbps.load(Ordering::Relaxed);
    if mbps == 0 {
        return;
    }
    let bytes_per_sec = mbps * 1024 * 1024;
    *window_bytes += chunk_len;
    let expected = Duration::from_secs_f64(*window_bytes as f64 / bytes_per_sec as f64);
    let elapsed = window_start.elapsed();
    if expected > elapsed {
        tokio::time::sleep(expected - elapsed).await;
    }
    if window_start.elapsed() >= Duration::from_secs(2) {
        *window_start = Instant::now();
        *window_bytes = 0;
    }
}

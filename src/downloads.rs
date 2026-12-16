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
    semaphore: Arc<Mutex<Arc<Semaphore>>>,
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
            semaphore: Arc::new(Mutex::new(Arc::new(Semaphore::new(2)))), // Max 2 concurrent downloads
            speed_limit_mbps: Arc::new(AtomicU64::new(0)), // 0 = Unlimited
        }
    }

    pub fn set_speed_limit_mbps(&self, mbps: u64) {
        self.speed_limit_mbps.store(mbps, Ordering::Relaxed);
    }

    pub fn set_max_concurrent(&self, limit: usize) {
        let clamped = limit.clamp(1, 8);
        if let Ok(mut guard) = self.semaphore.lock() {
            *guard = Arc::new(Semaphore::new(clamped));
        }
    }

    pub fn list_tasks(&self) -> Vec<DownloadTask> {
        // Canonical lock order: tasks -> order (matches start_download to prevent AB-BA deadlock)
        let tasks = self.tasks.lock().unwrap_or_else(|e| e.into_inner());
        let order = self.order.lock().unwrap_or_else(|e| e.into_inner());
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
        let (dest, was_active) = {
            let mut tasks = self.tasks.lock().unwrap_or_else(|e| e.into_inner());
            let info = tasks.get(id).map(|t| {
                t.cancel_flag.store(true, Ordering::Relaxed);
                let active = matches!(
                    t.status,
                    DownloadStatus::Downloading | DownloadStatus::Queued
                );
                (t.dest_path.clone(), active)
            });
            tasks.remove(id);
            match info {
                Some((p, a)) => (Some(p), a),
                None => (None, false),
            }
        };
        {
            let mut order = self.order.lock().unwrap_or_else(|e| e.into_inner());
            order.retain(|x| x != id);
        }
        // If actively downloading, the cancelled worker drops the file handle and removes it cleanly
        // (avoids Windows SHARING_VIOLATION). Otherwise remove immediately.
        if !was_active {
            if let Some(path) = dest {
                if path.exists() {
                    std::fs::remove_file(&path)?;
                }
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

    pub fn resume<F>(&self, id: &str, on_update: F)
    where
        F: Fn() + Send + Sync + 'static,
    {
        let maybe = {
            let mut tasks = self.tasks.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(t) = tasks.get_mut(id) {
                let can_resume_status = matches!(
                    t.status,
                    DownloadStatus::Paused
                        | DownloadStatus::Failed(_)
                        | DownloadStatus::Cancelled
                );
                if !t.can_retry || !can_resume_status {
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
            if let Some(prev) = tasks.get(&id) {
                // Cancel any existing worker for this item so two workers never write the same file
                prev.cancel_flag.store(true, Ordering::Relaxed);
            } else {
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
        let sem = self.semaphore.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let limit_ref = self.speed_limit_mbps.clone();

        tokio::spawn(async move {
            let _permit = match sem.acquire_owned().await {
                Ok(p) => p,
                Err(_) => return,
            };

            if cancel_flag.load(Ordering::Relaxed) {
                let should_remove_file = {
                    let mut tasks = tasks_map.lock().unwrap_or_else(|e| e.into_inner());
                    match tasks.get_mut(&id) {
                        Some(t) if Arc::ptr_eq(&t.cancel_flag, &cancel_flag) => {
                            t.status = DownloadStatus::Cancelled;
                            true
                        }
                        None => true, // Entry was deleted via delete_file_and_remove while queued
                        Some(_) => false, // Replaced by a newer worker for the same id
                    }
                };
                if should_remove_file {
                    let _ = tokio::fs::remove_file(&dest_path).await;
                }
                cb();
                return;
            }

            if pause_flag.load(Ordering::Relaxed) {
                let mut tasks = tasks_map.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(t) = tasks.get_mut(&id) {
                    if Arc::ptr_eq(&t.cancel_flag, &cancel_flag) {
                        t.status = DownloadStatus::Paused;
                    }
                }
                drop(tasks);
                cb();
                return;
            }

            {
                let mut tasks = tasks_map.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(t) = tasks.get_mut(&id) {
                    if !Arc::ptr_eq(&t.cancel_flag, &cancel_flag) {
                        return;
                    }
                    t.status = DownloadStatus::Downloading;
                } else {
                    return;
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
                        if Arc::ptr_eq(&t.cancel_flag, &cancel_flag) {
                            t.downloaded_bytes = downloaded;
                            t.speed_bps = speed_bps;
                            if total > 0 {
                                t.total_bytes = total;
                            }
                        }
                    }
                    cb();
                },
            )
            .await;

            let was_cancelled = res.is_err() && cancel_flag.load(Ordering::Relaxed);
            let was_paused = res.is_err() && pause_flag.load(Ordering::Relaxed) && !was_cancelled;
            let is_still_owner_or_deleted = {
                let mut tasks = tasks_map.lock().unwrap_or_else(|e| e.into_inner());
                match tasks.get_mut(&id) {
                    Some(t) if Arc::ptr_eq(&t.cancel_flag, &cancel_flag) => {
                        t.speed_bps = 0;
                        t.status = match res {
                            Ok(()) => DownloadStatus::Completed,
                            Err(_) if was_cancelled => DownloadStatus::Cancelled,
                            Err(_) if was_paused => DownloadStatus::Paused,
                            Err(e) => DownloadStatus::Failed(e.to_string()),
                        };
                        true
                    }
                    None => true, // Entry was removed via delete_file_and_remove
                    Some(_) => false, // Replaced by a newer worker — do NOT delete its file
                }
            };
            if was_cancelled && is_still_owner_or_deleted {
                let _ = tokio::fs::remove_file(&dest_path).await;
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
            let client = Client::builder()
                .danger_accept_invalid_certs(true)
                .connect_timeout(Duration::from_secs(15))
                .build()?;
            let mut req = client.get(&item.remote_path);
            if let Some(user) = server.username.as_deref().filter(|s| !s.is_empty()) {
                req = req.basic_auth(user, server.password.as_deref());
            }
            if existing_len > 0 {
                req = req.header(header::RANGE, format!("bytes={existing_len}-"));
            }
            let mut resp = req.send().await?;
            if resp.status() == reqwest::StatusCode::RANGE_NOT_SATISFIABLE && existing_len > 0 {
                if item.size_bytes > 0 && existing_len >= item.size_bytes {
                    return Ok(());
                }
                // Restart from byte 0 if remote file shrank or doesn't support this range
                let mut fresh_req = client.get(&item.remote_path);
                if let Some(user) = server.username.as_deref().filter(|s| !s.is_empty()) {
                    fresh_req = fresh_req.basic_auth(user, server.password.as_deref());
                }
                resp = fresh_req.send().await?;
            }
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
            while let Some(chunk) = tokio::time::timeout(Duration::from_secs(30), stream.next())
                .await
                .map_err(|_| anyhow!("Download timed out waiting for server data"))?
            {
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
        ServerKind::LocalFolder => {
            let base = PathBuf::from(server.host_or_url.trim());
            let trimmed = item.remote_path.trim().trim_start_matches(['/', '\\']);
            let cand = Path::new(trimmed);
            let src = if cand.is_absolute() {
                cand.to_path_buf()
            } else {
                base.join(trimmed)
            };
            let copied = tokio::fs::copy(&src, dest).await?;
            on_progress(copied, copied, 0);
        }
        ServerKind::Ftp => {
            let ftp_src = FtpSource::new(server.clone());
            let mut ftp = ftp_src.connect().await?;
            let total = match ftp.size(&item.remote_path).await {
                Ok(s) if s > 0 => s as u64,
                _ => item.size_bytes,
            };
            if total > 0 && existing_len >= total {
                on_progress(existing_len, total, 0);
                return Ok(());
            }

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
                let n = match tokio::time::timeout(Duration::from_secs(30), stream.read(&mut buf)).await {
                    Ok(Ok(n)) => n,
                    Ok(Err(e)) => return Err(e.into()),
                    Err(_) => return Err(anyhow!("FTP download timed out waiting for data")),
                };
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

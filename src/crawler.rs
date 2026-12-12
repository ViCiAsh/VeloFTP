use crate::models::{MediaItem, ServerConfig};
use crate::parser::{extension_of, is_subtitle_file, is_video_file, parse_media_filename};
use crate::sources::create_source;
use anyhow::Result;
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tracing::{info, warn};

#[derive(Clone, Default)]
pub struct CrawlControl {
    pub paused: Arc<AtomicBool>,
    pub cancelled: Arc<AtomicBool>,
    pub cancel_notify: Arc<tokio::sync::Notify>,
}

impl CrawlControl {
    pub fn reset(&self) {
        self.paused.store(false, Ordering::Relaxed);
        self.cancelled.store(false, Ordering::Relaxed);
    }
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Relaxed);
        self.paused.store(false, Ordering::Relaxed);
        self.cancel_notify.notify_waiters();
    }
    pub fn is_paused(&self) -> bool {
        self.paused.load(Ordering::Relaxed)
    }
    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Relaxed)
    }
}

pub fn now_unix_ts() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[derive(Debug, Clone)]
pub struct CrawlProgress {
    pub dirs_scanned: usize,
    pub dirs_total: usize,
    pub files_found: usize,
    pub new_items: Vec<MediaItem>,
}

pub async fn crawl_server<F>(
    server: &ServerConfig,
    max_depth: usize,
    control: &CrawlControl,
    mut on_progress: F,
) -> Result<Vec<MediaItem>>
where
    F: FnMut(CrawlProgress),
{
    let source = create_source(server)?;
    let start_path = if server.root_path.trim().is_empty() {
        "/"
    } else {
        server.root_path.trim()
    };

    let excludes: Vec<String> = server
        .exclude_folders
        .split(',')
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect();

    // Seed parent_folders from BOTH the server's base URL path AND root_path so
    // servers like "http://172.16.50.7" with root_path "/Anime/Demon Slayer" carry full folder context.
    let initial_parents: Vec<String> = {
        let mut segs: Vec<String> = Vec::new();
        if let Ok(parsed_url) = url::Url::parse(&server.host_or_url) {
            for seg in parsed_url.path().split('/').filter(|s| !s.is_empty()) {
                let dec = percent_encoding::percent_decode_str(seg)
                    .decode_utf8_lossy()
                    .to_string();
                if !dec.is_empty() {
                    segs.push(dec);
                }
            }
        }
        for seg in start_path.split('/').filter(|s| !s.is_empty()) {
            let dec = percent_encoding::percent_decode_str(seg)
                .decode_utf8_lossy()
                .to_string();
            if !dec.is_empty() && segs.last().map(|s| s != &dec).unwrap_or(true) {
                segs.push(dec);
            }
        }
        segs
    };

    let mut queue: VecDeque<(String, usize, Vec<String>)> = VecDeque::new();
    let mut visited: std::collections::HashSet<String> = std::collections::HashSet::new();
    visited.insert(start_path.to_ascii_lowercase());
    queue.push_back((start_path.to_string(), 0, initial_parents));

    let effective_max_depth = max_depth.max(1);
    let mut items = Vec::new();
    let mut dirs_scanned = 0usize;
    let ts = now_unix_ts();

    while let Some((dir_path, depth, parent_folders)) = queue.pop_front() {
        while control.is_paused() && !control.is_cancelled() {
            let notified = control.cancel_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if control.is_cancelled() {
                break;
            }
            tokio::select! {
                biased;
                _ = &mut notified => break,
                _ = tokio::time::sleep(Duration::from_millis(150)) => {}
            }
        }
        let notified = control.cancel_notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if control.is_cancelled() {
            info!("Crawl cancelled on '{}' after {dirs_scanned} dirs ({} videos)", server.name, items.len());
            break;
        }
        dirs_scanned += 1;
        let list_res = tokio::select! {
            biased;
            _ = &mut notified => {
                info!("Crawl aborted mid-request on '{}' after {dirs_scanned} dirs ({} videos)", server.name, items.len());
                break;
            }
            res = source.list_dir(&dir_path) => res,
        };
        if control.is_cancelled() {
            break;
        }
        let entries = match list_res {
            Ok(list) => list,
            Err(err) => {
                warn!("Skipping '{dir_path}' on '{}': {err:#}", server.name);
                continue;
            }
        };

        // Map subtitle stems in this directory so sidecar .srt/.vtt files pair automatically
        let mut subtitle_map: HashMap<String, String> = HashMap::new();
        for entry in &entries {
            if !entry.is_dir && is_subtitle_file(&entry.name) {
                if let Some(stem) = base_stem_for_sub(&entry.name) {
                    subtitle_map.insert(stem, entry.path.clone());
                }
            }
        }

        let mut dir_items = Vec::new();
        for entry in entries {
            if entry.is_dir {
                let name_low = entry.name.to_ascii_lowercase();
                let is_excluded = excludes.iter().any(|ex| name_low == *ex || name_low.contains(ex));
                let visit_key = entry.path.to_ascii_lowercase();
                if !is_excluded && depth < effective_max_depth && visited.insert(visit_key) {
                    let mut next_parents = parent_folders.clone();
                    next_parents.push(entry.name.clone());
                    queue.push_back((entry.path, depth + 1, next_parents));
                }
            } else if is_video_file(&entry.name) {
                let parsed = parse_media_filename(&entry.name, &parent_folders);
                let ext = extension_of(&entry.name).unwrap_or_default();
                let id = make_media_id(&server.id, &entry.path);
                let video_stem = entry
                    .name
                    .rfind('.')
                    .map(|i| entry.name[..i].to_ascii_lowercase())
                    .unwrap_or_default();
                let sidecar = subtitle_map.get(&video_stem).cloned();

                let media_item = MediaItem {
                    id,
                    server_id: server.id.clone(),
                    server_name: server.name.clone(),
                    remote_path: entry.path,
                    file_name: entry.name,
                    size_bytes: entry.size_bytes,
                    extension: ext,
                    kind: parsed.kind,
                    category: parsed.category,
                    title: parsed.title,
                    year: parsed.year,
                    season: parsed.season,
                    episode: parsed.episode,
                    quality: parsed.quality,
                    tmdb_key: Some(parsed.tmdb_key),
                    sidecar_subtitle_path: sidecar,
                    added_ts: ts,
                };
                dir_items.push(media_item.clone());
                items.push(media_item);
            }
        }

        on_progress(CrawlProgress {
            dirs_scanned,
            dirs_total: dirs_scanned + queue.len(),
            files_found: items.len(),
            new_items: dir_items,
        });
    }

    info!(
        "Crawled '{}' ({dirs_scanned} dirs, {} video files)",
        server.name,
        items.len()
    );
    Ok(items)
}

fn base_stem_for_sub(name: &str) -> Option<String> {
    let without_ext = &name[..name.rfind('.')?];
    // Handle e.g. "Movie.en.srt" or "Movie.eng.srt" -> "movie"
    let lower = without_ext.to_ascii_lowercase();
    for suffix in [".en", ".eng", ".english", ".bn", ".ben", ".hi", ".jpn"] {
        if let Some(stripped) = lower.strip_suffix(suffix) {
            return Some(stripped.to_string());
        }
    }
    Some(lower)
}

fn make_media_id(server_id: &str, remote_path: &str) -> String {
    let mut hash: u64 = 0xcbf29ce484222325;
    for b in server_id
        .as_bytes()
        .iter()
        .chain(b"::".iter())
        .chain(remote_path.as_bytes().iter())
    {
        hash ^= *b as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("{server_id}-{hash:016x}")
}

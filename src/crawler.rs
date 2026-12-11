use crate::models::{MediaItem, ServerConfig};
use crate::parser::{extension_of, is_video_file, parse_media_filename};
use crate::sources::create_source;
use anyhow::Result;
use std::collections::VecDeque;
use std::time::{SystemTime, UNIX_EPOCH};
use tracing::{info, warn};

pub fn now_unix_ts() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[derive(Debug, Clone)]
pub struct CrawlProgress {
    pub dirs_scanned: usize,
    pub files_found: usize,
}

pub async fn crawl_server<F>(
    server: &ServerConfig,
    max_depth: usize,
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

    let mut queue: VecDeque<(String, usize, Vec<String>)> = VecDeque::new();
    queue.push_back((start_path.to_string(), 0, Vec::new()));

    let mut items = Vec::new();
    let mut dirs_scanned = 0usize;
    let ts = now_unix_ts();

    while let Some((dir_path, depth, parent_folders)) = queue.pop_front() {
        dirs_scanned += 1;
        let entries = match source.list_dir(&dir_path).await {
            Ok(list) => list,
            Err(err) => {
                warn!("Skipping '{dir_path}' on '{}': {err:#}", server.name);
                continue;
            }
        };

        for entry in entries {
            if entry.is_dir {
                if depth < max_depth {
                    let mut next_parents = parent_folders.clone();
                    next_parents.push(entry.name.clone());
                    queue.push_back((entry.path, depth + 1, next_parents));
                }
            } else if is_video_file(&entry.name) {
                let parsed = parse_media_filename(&entry.name, &parent_folders);
                let ext = extension_of(&entry.name).unwrap_or_default();
                let id = make_media_id(&server.id, &entry.path);
                items.push(MediaItem {
                    id,
                    server_id: server.id.clone(),
                    server_name: server.name.clone(),
                    remote_path: entry.path,
                    file_name: entry.name,
                    size_bytes: entry.size_bytes,
                    extension: ext,
                    kind: parsed.kind,
                    title: parsed.title,
                    year: parsed.year,
                    season: parsed.season,
                    episode: parsed.episode,
                    quality: parsed.quality,
                    tmdb_key: Some(parsed.tmdb_key),
                    added_ts: ts,
                });
            }
        }

        on_progress(CrawlProgress {
            dirs_scanned,
            files_found: items.len(),
        });
    }

    info!(
        "Crawled '{}' ({dirs_scanned} dirs, {} video files)",
        server.name,
        items.len()
    );
    Ok(items)
}

fn make_media_id(server_id: &str, remote_path: &str) -> String {
    // Simple deterministic FNV-1a 64-bit hex ID so re-indexing keeps stable IDs for watch history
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

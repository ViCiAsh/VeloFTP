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

fn tokenize_search_name(s: &str) -> Vec<String> {
    s.to_lowercase()
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { ' ' })
        .collect::<String>()
        .split_whitespace()
        .filter(|w| w.len() >= 2 && !matches!(*w, "the" | "and" | "for" | "with" | "from"))
        .map(|w| w.to_string())
        .collect()
}

fn is_video_filename(name: &str) -> bool {
    let ext = name
        .rsplit('.')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    matches!(
        ext.as_str(),
        "mkv" | "mp4" | "avi" | "mov" | "webm" | "m4v" | "ts" | "m2ts" | "wmv" | "flv"
    )
}

/// On-demand live search on an FTP / HTTP Index / Local Folder server for a specific movie or episode.
/// Uses a bounded priority BFS (max 24 dirs, 10s timeout) so clicking "Streams" stays fast.
pub async fn live_search_server_for_title(
    config: &ServerConfig,
    title: &str,
    season: Option<u16>,
    episode: Option<u16>,
) -> Vec<RemoteEntry> {
    let Ok(source) = create_source(config) else {
        return Vec::new();
    };
    let title_tokens = tokenize_search_name(title);
    if title_tokens.is_empty() {
        return Vec::new();
    }

    let excludes: Vec<String> = config
        .exclude_folders
        .split([',', ';', '\n'])
        .map(|s| s.trim().to_lowercase())
        .filter(|s| !s.is_empty())
        .collect();

    let is_series = season.is_some() && episode.is_some();
    let root = if config.root_path.trim().is_empty() {
        "/".to_string()
    } else {
        config.root_path.trim().to_string()
    };

    // Priority queue: (score, depth, dir_path, ancestor_names)
    let mut queue: Vec<(i32, usize, String, Vec<String>)> = vec![(50, 0, root, Vec::new())];
    let mut visited = std::collections::HashSet::new();
    let mut matches: Vec<RemoteEntry> = Vec::new();
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
    let mut dirs_checked = 0usize;

    while !queue.is_empty() && dirs_checked < 24 && matches.len() < 8 {
        if tokio::time::Instant::now() >= deadline {
            break;
        }
        // Pop highest-priority directory
        let best_pos = queue
            .iter()
            .enumerate()
            .max_by_key(|(_, item)| item.0)
            .map(|(i, _)| i)
            .unwrap_or(0);
        let (_, depth, dir_path, ancestors) = queue.swap_remove(best_pos);
        if !visited.insert(dir_path.clone()) {
            continue;
        }
        dirs_checked += 1;

        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let Ok(Ok(entries)) = tokio::time::timeout(remaining.min(std::time::Duration::from_secs(4)), source.list_dir(&dir_path)).await else {
            continue;
        };

        for entry in entries {
            let low_name = entry.name.to_lowercase();
            if entry.is_dir {
                if depth >= 4 || excludes.iter().any(|ex| low_name.contains(ex)) {
                    continue;
                }
                let dir_tokens = tokenize_search_name(&entry.name);
                let token_hits = title_tokens
                    .iter()
                    .filter(|t| dir_tokens.iter().any(|dt| dt == *t || dt.contains(t.as_str())))
                    .count();
                let mut score = if token_hits == title_tokens.len() {
                    200
                } else if token_hits > 0 {
                    80 + (token_hits as i32) * 30
                } else if is_series && (low_name.contains("season") || low_name.starts_with('s')) {
                    let s_match = season
                        .map(|s| low_name.contains(&format!("season {s}")) || low_name.contains(&format!("s{s:02}")) || low_name == format!("s{s}"))
                        .unwrap_or(false);
                    if s_match { 180 } else { 15 }
                } else if !is_series && (low_name.contains("movie") || low_name.contains("film") || low_name.contains("english") || low_name.contains("hollywood") || low_name.contains("hindi") || low_name.contains("animation")) {
                    30
                } else if is_series && (low_name.contains("series") || low_name.contains("tv") || low_name.contains("anime") || low_name.contains("show") || low_name.contains("drama")) {
                    30
                } else {
                    5
                };
                // Boost if parent already matched the title
                if ancestors.iter().any(|a| {
                    let at = tokenize_search_name(a);
                    title_tokens.iter().all(|t| at.iter().any(|x| x == t))
                }) {
                    score += 60;
                }
                if score >= 20 || depth == 0 {
                    let mut next_anc = ancestors.clone();
                    next_anc.push(entry.name.clone());
                    queue.push((score, depth + 1, entry.path, next_anc));
                }
            } else if is_video_filename(&entry.name) {
                let parsed = crate::parser::parse_media_filename(&entry.name, &ancestors);
                let parsed_tokens = tokenize_search_name(&parsed.title);
                let file_tokens = tokenize_search_name(&entry.name);
                let anc_joined = ancestors.join(" ");
                let anc_tokens = tokenize_search_name(&anc_joined);

                let hits = title_tokens
                    .iter()
                    .filter(|t| {
                        parsed_tokens.iter().any(|pt| pt == *t)
                            || file_tokens.iter().any(|ft| ft == *t)
                            || anc_tokens.iter().any(|at| at == *t)
                    })
                    .count();

                let min_needed = if title_tokens.len() <= 2 {
                    title_tokens.len()
                } else {
                    title_tokens.len().saturating_sub(1)
                };
                if hits < min_needed {
                    continue;
                }
                if let (Some(req_s), Some(req_e)) = (season, episode) {
                    let ep_ok = parsed.episode == Some(req_e)
                        && (parsed.season == Some(req_s) || (req_s == 1 && parsed.season.is_none()));
                    if !ep_ok {
                        continue;
                    }
                }
                matches.push(entry);
            }
        }
    }

    matches
}

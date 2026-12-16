use crate::crawler::now_unix_ts;
use crate::models::{MediaItem, MediaKind, TmdbMetadata};
use crate::storage::Storage;
use anyhow::Result;
use reqwest::Client;
use serde::Deserialize;
use std::path::Path;
use tracing::warn;

const TMDB_API_BASE: &str = "https://api.themoviedb.org/3";
const TMDB_IMG_BASE: &str = "https://image.tmdb.org/t/p";

#[derive(Deserialize)]
struct SearchResp {
    results: Vec<SearchHit>,
}

#[derive(Deserialize)]
struct SearchHit {
    id: u64,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    overview: String,
    #[serde(default)]
    release_date: Option<String>,
    #[serde(default)]
    first_air_date: Option<String>,
    #[serde(default)]
    vote_average: Option<f32>,
    #[serde(default)]
    poster_path: Option<String>,
    #[serde(default)]
    backdrop_path: Option<String>,
    #[serde(default)]
    original_language: Option<String>,
}

#[derive(Deserialize)]
struct DetailResp {
    #[serde(default)]
    genres: Vec<GenreObj>,
}

#[derive(Deserialize)]
struct GenreObj {
    name: String,
}

#[allow(dead_code)]
pub async fn enrich_missing_tmdb(storage: &Storage, api_key: &str, items: &[MediaItem]) -> usize {
    let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    enrich_missing_tmdb_with_progress(storage, api_key, items, &cancel, |_, _, _, _| {}).await
}

pub async fn enrich_missing_tmdb_with_progress<F>(
    storage: &Storage,
    api_key: &str,
    items: &[MediaItem],
    cancel: &std::sync::Arc<std::sync::atomic::AtomicBool>,
    on_progress: F,
) -> usize
where
    F: Fn(usize, usize, &str, usize) + Send + Sync + 'static,
{
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    let api_key = api_key.trim().to_string();
    if api_key.is_empty() {
        return 0;
    }

    let client = match Client::builder()
        .timeout(std::time::Duration::from_secs(12))
        .build()
    {
        Ok(c) => c,
        Err(_) => return 0,
    };

    let mut seen_keys = std::collections::HashSet::new();
    let mut pending: Vec<(String, MediaItem)> = Vec::new();
    for item in items {
        if cancel.load(Ordering::Relaxed) {
            return 0;
        }
        let Some(key) = item.tmdb_key.as_deref() else {
            continue;
        };
        if !seen_keys.insert(key.to_string()) {
            continue;
        }
        if let Ok(Some(_)) = storage.get_tmdb(key) {
            continue;
        }
        pending.push((key.to_string(), item.clone()));
    }

    let total = pending.len();
    if total == 0 {
        return 0;
    }

    let done = Arc::new(AtomicUsize::new(0));
    let updated = Arc::new(AtomicUsize::new(0));
    let sem = Arc::new(tokio::sync::Semaphore::new(4));
    let cb = Arc::new(on_progress);
    let mut set = tokio::task::JoinSet::new();

    for (key, item) in pending {
        if cancel.load(Ordering::Relaxed) {
            set.abort_all();
            break;
        }
        let permit = loop {
            if cancel.load(Ordering::Relaxed) {
                set.abort_all();
                return updated.load(Ordering::Relaxed);
            }
            tokio::select! {
                res = sem.clone().acquire_owned() => {
                    match res {
                        Ok(p) => break p,
                        Err(_) => {
                            set.abort_all();
                            return updated.load(Ordering::Relaxed);
                        }
                    }
                }
                _ = tokio::time::sleep(std::time::Duration::from_millis(40)) => {}
            }
        };
        if cancel.load(Ordering::Relaxed) {
            drop(permit);
            set.abort_all();
            break;
        }
        let client = client.clone();
        let storage = storage.clone();
        let api_key = api_key.clone();
        let done_c = done.clone();
        let upd_c = updated.clone();
        let cb_c = cb.clone();
        let cancel_c = cancel.clone();
        set.spawn(async move {
            let _permit = permit;
            if cancel_c.load(Ordering::Relaxed) {
                return;
            }
            match fetch_and_cache(&client, &storage, &api_key, &key, &item).await {
                Ok(true) => {
                    upd_c.fetch_add(1, Ordering::Relaxed);
                }
                Ok(false) => {}
                Err(e) => warn!("TMDB fetch failed for '{}': {e:#}", item.title),
            }
            if !cancel_c.load(Ordering::Relaxed) {
                let d = done_c.fetch_add(1, Ordering::Relaxed) + 1;
                let u = upd_c.load(Ordering::Relaxed);
                cb_c(d, total, &item.title, u);
            }
        });
    }

    // Drain remaining tasks while immediately aborting all in-flight HTTP requests on cancel
    loop {
        if cancel.load(Ordering::Relaxed) {
            set.abort_all();
            break;
        }
        tokio::select! {
            next = set.join_next() => {
                if next.is_none() {
                    break;
                }
            }
            _ = tokio::time::sleep(std::time::Duration::from_millis(40)) => {}
        }
    }
    updated.load(Ordering::Relaxed)
}

async fn fetch_and_cache(
    client: &Client,
    storage: &Storage,
    api_key: &str,
    key: &str,
    item: &MediaItem,
) -> Result<bool> {
    let media_type = match item.kind {
        MediaKind::Episode => "tv",
        _ => "movie",
    };

    let mut url = format!(
        "{TMDB_API_BASE}/search/{media_type}?query={}",
        urlencoding_simple(&item.title)
    );
    if media_type == "movie" {
        if let Some(y) = item.year {
            url.push_str(&format!("&year={y}"));
        }
    }

    let resp = send_tmdb_get(client, &url, api_key).await?;
    if !resp.status().is_success() {
        return Ok(false);
    }

    let search: SearchResp = resp.json().await?;
    let Some(hit) = search.results.into_iter().next() else {
        return Ok(false);
    };

    // Fetch genres from detail endpoint
    let detail_url = format!("{TMDB_API_BASE}/{media_type}/{}", hit.id);
    let genres = match send_tmdb_get(client, &detail_url, api_key).await {
        Ok(r) if r.status().is_success() => r
            .json::<DetailResp>()
            .await
            .map(|d| d.genres.into_iter().map(|g| g.name).collect())
            .unwrap_or_default(),
        _ => Vec::new(),
    };

    let safe_key: String = key
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    let file_prefix = format!("{safe_key}_{}", hit.id);

    let poster_local_path = match hit.poster_path.as_deref() {
        Some(p) => {
            let dest = storage.posters_dir().join(format!("{file_prefix}_poster.jpg"));
            download_image(client, &format!("{TMDB_IMG_BASE}/w342{p}"), &dest).await
        }
        None => None,
    };

    let backdrop_local_path = match hit.backdrop_path.as_deref() {
        Some(p) => {
            let dest = storage
                .posters_dir()
                .join(format!("{file_prefix}_backdrop.jpg"));
            download_image(client, &format!("{TMDB_IMG_BASE}/w780{p}"), &dest).await
        }
        None => None,
    };

    let release_year = hit
        .release_date
        .or(hit.first_air_date)
        .and_then(|d| d.get(..4).map(|y| y.to_string()));

    let meta = TmdbMetadata {
        key: key.to_string(),
        tmdb_id: hit.id,
        media_type: media_type.to_string(),
        title: hit.title.or(hit.name).unwrap_or_else(|| item.title.clone()),
        overview: hit.overview,
        release_year,
        rating: hit.vote_average,
        genres,
        original_language: hit.original_language,
        poster_local_path,
        backdrop_local_path,
        fetched_ts: now_unix_ts(),
    };

    storage.put_tmdb(&meta)?;
    Ok(true)
}

async fn send_tmdb_get(
    client: &Client,
    url: &str,
    api_key: &str,
) -> Result<reqwest::Response> {
    // Support both v3 api_key and v4 Bearer token
    if api_key.len() > 40 {
        Ok(client.get(url).bearer_auth(api_key).send().await?)
    } else {
        let sep = if url.contains('?') { '&' } else { '?' };
        let full = format!("{url}{sep}api_key={api_key}");
        Ok(client.get(full).send().await?)
    }
}

async fn download_image(client: &Client, url: &str, dest: &Path) -> Option<String> {
    if dest.exists() {
        return Some(dest.to_string_lossy().to_string());
    }
    let resp = client.get(url).send().await.ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let bytes = resp.bytes().await.ok()?;
    tokio::fs::write(dest, &bytes).await.ok()?;
    Some(dest.to_string_lossy().to_string())
}

#[derive(Debug, Clone)]
pub struct TmdbMatchCandidate {
    pub tmdb_id: u64,
    pub media_type: String,
    pub title: String,
    pub year: String,
    pub rating: String,
}

#[derive(Deserialize)]
struct TmdbDetailResp {
    id: u64,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    overview: String,
    #[serde(default)]
    release_date: Option<String>,
    #[serde(default)]
    first_air_date: Option<String>,
    #[serde(default)]
    vote_average: Option<f32>,
    #[serde(default)]
    poster_path: Option<String>,
    #[serde(default)]
    backdrop_path: Option<String>,
    #[serde(default)]
    original_language: Option<String>,
    #[serde(default)]
    genres: Vec<TmdbGenreObj>,
}

#[derive(Deserialize)]
struct TmdbGenreObj {
    name: String,
}

pub async fn search_tmdb_candidates(
    api_key: &str,
    query: &str,
    is_show: bool,
) -> Result<Vec<TmdbMatchCandidate>> {
    let api_key = api_key.trim();
    if api_key.is_empty() {
        return Err(anyhow::anyhow!("Enter a TMDB API key in Settings first"));
    }
    let media_type = if is_show { "tv" } else { "movie" };
    let client = Client::builder()
        .timeout(std::time::Duration::from_secs(12))
        .build()?;
    let url = format!(
        "{TMDB_API_BASE}/search/{media_type}?query={}",
        urlencoding_simple(query.trim())
    );
    let resp = send_tmdb_get(&client, &url, api_key).await?;
    if !resp.status().is_success() {
        return Err(anyhow::anyhow!("TMDB returned HTTP {}", resp.status()));
    }
    let search: SearchResp = resp.json().await?;
    let hits = search
        .results
        .into_iter()
        .take(8)
        .map(|h| {
            let title = h.title.or(h.name).unwrap_or_else(|| "Untitled".to_string());
            let year = h
                .release_date
                .or(h.first_air_date)
                .and_then(|d| d.get(..4).map(|y| y.to_string()))
                .unwrap_or_default();
            let rating = h
                .vote_average
                .filter(|r| *r > 0.0)
                .map(|r| format!("{r:.1}"))
                .unwrap_or_default();
            TmdbMatchCandidate {
                tmdb_id: h.id,
                media_type: media_type.to_string(),
                title,
                year,
                rating,
            }
        })
        .collect();
    Ok(hits)
}

pub async fn apply_manual_tmdb_match(
    storage: &Storage,
    api_key: &str,
    item_key: &str,
    tmdb_id: u64,
    media_type: &str,
) -> Result<TmdbMetadata> {
    let api_key = api_key.trim();
    let client = Client::builder()
        .timeout(std::time::Duration::from_secs(12))
        .build()?;
    let url = format!("{TMDB_API_BASE}/{media_type}/{tmdb_id}");
    let resp = send_tmdb_get(&client, &url, api_key).await?;
    if !resp.status().is_success() {
        return Err(anyhow::anyhow!("TMDB detail HTTP {}", resp.status()));
    }
    let det: TmdbDetailResp = resp.json().await?;
    let safe_key: String = item_key
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    // Use tmdb_id suffix so fixed poster bypasses any cached old poster image
    let poster_local_path = match det.poster_path.as_deref() {
        Some(p) => {
            let dest = storage
                .posters_dir()
                .join(format!("{safe_key}_{tmdb_id}_poster.jpg"));
            download_image(&client, &format!("{TMDB_IMG_BASE}/w342{p}"), &dest).await
        }
        None => None,
    };
    let backdrop_local_path = match det.backdrop_path.as_deref() {
        Some(p) => {
            let dest = storage
                .posters_dir()
                .join(format!("{safe_key}_{tmdb_id}_backdrop.jpg"));
            download_image(&client, &format!("{TMDB_IMG_BASE}/w780{p}"), &dest).await
        }
        None => None,
    };
    let release_year = det
        .release_date
        .or(det.first_air_date)
        .and_then(|d| d.get(..4).map(|y| y.to_string()));
    let genres: Vec<String> = det.genres.into_iter().map(|g| g.name).collect();
    let meta = TmdbMetadata {
        key: item_key.to_string(),
        tmdb_id: det.id,
        media_type: media_type.to_string(),
        title: det.title.or(det.name).unwrap_or_else(|| "Untitled".to_string()),
        overview: det.overview,
        release_year,
        rating: det.vote_average,
        genres,
        original_language: det.original_language,
        poster_local_path,
        backdrop_local_path,
        fetched_ts: now_unix_ts(),
    };
    storage.put_tmdb(&meta)?;
    Ok(meta)
}

fn urlencoding_simple(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            b' ' => out.push_str("%20"),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

// T08: Paginated TMDB Search for Torrents

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct TmdbSearchResult {
    pub tmdb_id: u64,
    pub media_type: String, // "movie" or "tv"
    pub title: String,
    pub overview: String,
    pub release_date: Option<String>,
    pub first_air_date: Option<String>,
    pub vote_average: Option<f32>,
    pub poster_path: Option<String>,
    pub backdrop_path: Option<String>,
    pub original_language: Option<String>,
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct TmdbSearchPage {
    pub results: Vec<TmdbSearchResult>,
    pub page: u32,
    pub total_pages: u32,
    pub total_results: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TmdbSearchType {
    All,
    Movies,
    Series,
}

impl TmdbSearchType {
    pub fn as_str(&self) -> &str {
        match self {
            TmdbSearchType::All => "multi",
            TmdbSearchType::Movies => "movie",
            TmdbSearchType::Series => "tv",
        }
    }
}

#[allow(dead_code)]
pub async fn search_tmdb_paginated(
    api_key: &str,
    query: &str,
    search_type: TmdbSearchType,
    page: u32,
) -> Result<TmdbSearchPage> {
    let api_key = api_key.trim();
    if api_key.is_empty() {
        return Err(anyhow::anyhow!("TMDB API key not configured"));
    }

    let client = Client::builder()
        .timeout(std::time::Duration::from_secs(12))
        .build()?;

    let media_type = search_type.as_str();
    let url = format!(
        "{TMDB_API_BASE}/search/{media_type}?query={}&page={}&include_adult=false",
        urlencoding_simple(query.trim()),
        page
    );

    let resp = send_tmdb_get(&client, &url, api_key).await?;
    if !resp.status().is_success() {
        return Err(anyhow::anyhow!("TMDB search HTTP {}", resp.status()));
    }

    #[derive(Deserialize)]
    struct SearchRespPage {
        page: u32,
        total_pages: u32,
        total_results: u32,
        results: Vec<SearchHit>,
    }

    let search: SearchRespPage = resp.json().await?;

    let results = search
        .results
        .into_iter()
        .filter(|hit| {
            if search_type == TmdbSearchType::Movies && hit.title.is_none() {
                return false;
            }
            if search_type == TmdbSearchType::Series && hit.name.is_none() {
                return false;
            }
            true
        })
        .map(|hit| {
            let (media_type_str, title) = if hit.title.is_some() {
                ("movie".to_string(), hit.title.unwrap_or_default())
            } else {
                ("tv".to_string(), hit.name.unwrap_or_default())
            };

            TmdbSearchResult {
                tmdb_id: hit.id,
                media_type: media_type_str,
                title,
                overview: hit.overview,
                release_date: hit.release_date,
                first_air_date: hit.first_air_date,
                vote_average: hit.vote_average,
                poster_path: hit.poster_path,
                backdrop_path: hit.backdrop_path,
                original_language: hit.original_language,
            }
        })
        .collect();

    Ok(TmdbSearchPage {
        results,
        page: search.page,
        total_pages: search.total_pages,
        total_results: search.total_results,
    })
}

#[cfg(test)]
mod torrent_search_tests {
    use super::*;

    #[test]
    fn test_search_type_as_str() {
        assert_eq!(TmdbSearchType::All.as_str(), "multi");
        assert_eq!(TmdbSearchType::Movies.as_str(), "movie");
        assert_eq!(TmdbSearchType::Series.as_str(), "tv");
    }

    #[test]
    fn test_tmdb_search_result_creation() {
        let result = TmdbSearchResult {
            tmdb_id: 12345,
            media_type: "movie".to_string(),
            title: "Test Movie".to_string(),
            overview: "Test overview".to_string(),
            release_date: Some("2023-01-01".to_string()),
            first_air_date: None,
            vote_average: Some(8.5),
            poster_path: Some("/poster.jpg".to_string()),
            backdrop_path: Some("/backdrop.jpg".to_string()),
            original_language: Some("en".to_string()),
        };

        assert_eq!(result.tmdb_id, 12345);
        assert_eq!(result.media_type, "movie");
        assert_eq!(result.title, "Test Movie");
    }

    #[test]
    fn test_tmdb_search_page_creation() {
        let page = TmdbSearchPage {
            results: vec![],
            page: 1,
            total_pages: 10,
            total_results: 200,
        };

        assert_eq!(page.page, 1);
        assert_eq!(page.total_pages, 10);
        assert_eq!(page.total_results, 200);
    }
}

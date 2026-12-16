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

#[derive(Clone, Deserialize)]
struct SearchHit {
    id: u64,
    #[serde(default)]
    media_type: Option<String>,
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
    genre_ids: Vec<u32>,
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

pub async fn send_tmdb_get(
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

pub async fn download_image(client: &Client, url: &str, dest: &Path) -> Option<String> {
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

/// Download and cache a TMDB image (e.g. `size = "w342"` or `"w780"`, `tmdb_path = "/abc.jpg"`)
/// into `posters_dir` and return the local file path.
pub async fn cache_tmdb_image(
    client: &Client,
    posters_dir: &Path,
    size: &str,
    tmdb_path: &str,
) -> Option<String> {
    let trimmed = tmdb_path.trim();
    if trimmed.is_empty() {
        return None;
    }
    let clean_name: String = trimmed
        .trim_start_matches('/')
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_' { c } else { '_' })
        .collect();
    if clean_name.is_empty() {
        return None;
    }
    let _ = tokio::fs::create_dir_all(posters_dir).await;
    let dest = posters_dir.join(format!("tmdb_{size}_{clean_name}"));
    let url = if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        trimmed.to_string()
    } else {
        format!("{TMDB_IMG_BASE}/{size}{trimmed}")
    };
    download_image(client, &url, &dest).await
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
    #[allow(dead_code)]
    All,
    Movies,
    Series,
    Anime,
}

impl TmdbSearchType {
    pub fn as_str(&self) -> &str {
        match self {
            TmdbSearchType::All => "multi",
            TmdbSearchType::Movies => "movie",
            TmdbSearchType::Series | TmdbSearchType::Anime => "tv",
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

    let all_filtered: Vec<SearchHit> = search
        .results
        .into_iter()
        .filter(|hit| {
            // Filter out person/collection hits from /search/multi
            if let Some(ref mt) = hit.media_type {
                if mt != "movie" && mt != "tv" {
                    return false;
                }
            }
            if search_type == TmdbSearchType::Movies && hit.title.is_none() {
                return false;
            }
            if matches!(search_type, TmdbSearchType::Series | TmdbSearchType::Anime)
                && hit.name.is_none()
            {
                return false;
            }
            true
        })
        .collect();

    let hits_to_map: Vec<SearchHit> = if search_type == TmdbSearchType::Anime {
        let anime_only: Vec<SearchHit> = all_filtered
            .iter()
            .filter(|h| {
                h.genre_ids.contains(&16)
                    || matches!(
                        h.original_language.as_deref(),
                        Some("ja") | Some("zh") | Some("ko")
                    )
            })
            .cloned()
            .collect();
        if anime_only.is_empty() {
            all_filtered
        } else {
            anime_only
        }
    } else {
        all_filtered
    };

    let results = hits_to_map
        .into_iter()
        .map(|hit| {
            let media_type_str = match hit.media_type.as_deref() {
                Some("movie") => "movie".to_string(),
                Some("tv") => "tv".to_string(),
                _ => {
                    if search_type == TmdbSearchType::Movies || hit.title.is_some() {
                        "movie".to_string()
                    } else {
                        "tv".to_string()
                    }
                }
            };
            let title = if media_type_str == "movie" {
                hit.title.or(hit.name).unwrap_or_default()
            } else {
                hit.name.or(hit.title).unwrap_or_default()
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

pub async fn fetch_tmdb_trending(
    api_key: &str,
    search_type: TmdbSearchType,
) -> Result<Vec<TmdbSearchResult>> {
    let api_key = api_key.trim();
    if api_key.is_empty() {
        return Err(anyhow::anyhow!("TMDB API key not configured"));
    }

    let client = Client::builder()
        .timeout(std::time::Duration::from_secs(12))
        .build()?;

    let url = match search_type {
        TmdbSearchType::All => format!("{TMDB_API_BASE}/trending/all/week"),
        TmdbSearchType::Movies => format!("{TMDB_API_BASE}/trending/movie/week"),
        TmdbSearchType::Series => format!("{TMDB_API_BASE}/trending/tv/week"),
        TmdbSearchType::Anime => format!(
            "{TMDB_API_BASE}/discover/tv?with_genres=16&with_origin_country=JP%7CCN%7CKR&sort_by=popularity.desc&include_adult=false"
        ),
    };

    let resp = send_tmdb_get(&client, &url, api_key).await?;
    if !resp.status().is_success() {
        return Err(anyhow::anyhow!("TMDB trending HTTP {}", resp.status()));
    }

    let search: SearchResp = resp.json().await?;
    let results = search
        .results
        .into_iter()
        .filter(|hit| match hit.media_type.as_deref() {
            Some("movie") | Some("tv") => true,
            Some(_) => false,
            None => true,
        })
        .map(|hit| {
            let media_type_str = match hit.media_type.as_deref() {
                Some("movie") => "movie".to_string(),
                Some("tv") => "tv".to_string(),
                _ => {
                    if search_type == TmdbSearchType::Movies || hit.title.is_some() {
                        "movie".to_string()
                    } else {
                        "tv".to_string()
                    }
                }
            };
            let title = if media_type_str == "movie" {
                hit.title.or(hit.name).unwrap_or_default()
            } else {
                hit.name.or(hit.title).unwrap_or_default()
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

    Ok(results)
}

fn tmdb_language_code(lang: &str) -> Option<&'static str> {
    match lang.trim() {
        "English" => Some("en"),
        "Japanese" => Some("ja"),
        "Korean" => Some("ko"),
        "Hindi" => Some("hi"),
        "Bengali" => Some("bn"),
        "Spanish" => Some("es"),
        "French" => Some("fr"),
        "Chinese" => Some("zh"),
        _ => None,
    }
}

fn tmdb_genre_id(genre: &str, is_tv: bool) -> Option<u32> {
    match genre.trim().to_lowercase().as_str() {
        "action" => Some(if is_tv { 10759 } else { 28 }),
        "adventure" => Some(if is_tv { 10759 } else { 12 }),
        "animation" => Some(16),
        "comedy" => Some(35),
        "crime" => Some(80),
        "documentary" => Some(99),
        "drama" => Some(18),
        "fantasy" => Some(if is_tv { 10765 } else { 14 }),
        "horror" => Some(27),
        "mystery" => Some(9648),
        "romance" => Some(10749),
        "sci-fi" | "science fiction" => Some(if is_tv { 10765 } else { 878 }),
        "thriller" => Some(53),
        _ => None,
    }
}

/// Fetch preference-tailored TMDB discovery catalog (Movies, TV Shows, Anime, Documentaries).
pub async fn discover_catalog_with_prefs(
    api_key: &str,
    kind: &str,      // "movie", "tv", "anime", "documentary"
    sort_mode: &str, // "Trending", "Popular", "Top Rated", "New Releases"
    genre: &str,     // "All Genres" or comma-separated / single genre name
    language: &str,  // "All", "English", "Japanese", etc.
    page: u32,
) -> Result<Vec<TmdbSearchResult>> {
    let api_key = api_key.trim();
    if api_key.is_empty() {
        return Ok(Vec::new());
    }
    let client = Client::builder()
        .timeout(std::time::Duration::from_secs(12))
        .build()?;

    let is_tv = matches!(kind, "tv" | "anime");
    let media_type_str = if is_tv { "tv" } else { "movie" };

    // Parse multi-select comma-separated languages (e.g. "English,Japanese,Korean")
    let lang_codes: Vec<&'static str> = if kind == "anime" {
        vec!["ja"]
    } else {
        let mut codes = Vec::new();
        for part in language.split(',') {
            let trimmed = part.trim();
            if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("all") {
                continue;
            }
            if let Some(code) = tmdb_language_code(trimmed) {
                if !codes.contains(&code) {
                    codes.push(code);
                }
            }
        }
        codes
    };

    // Parse multi-select comma-separated genres
    let mut user_genre_ids: Vec<u32> = Vec::new();
    for part in genre.split(',') {
        let trimmed = part.trim();
        if trimmed.is_empty()
            || trimmed.eq_ignore_ascii_case("all")
            || trimmed.eq_ignore_ascii_case("all genres")
        {
            continue;
        }
        if let Some(gid) = tmdb_genre_id(trimmed, is_tv) {
            if !user_genre_ids.contains(&gid) {
                user_genre_ids.push(gid);
            }
        }
    }

    // Build `with_genres` string:
    // - Movies / TV: OR-join (`|`) user genres so selecting multiple genres blends them.
    // - Anime / Documentary: anchor to 16 / 99 (TMDB v3 doesn't allow mixing `,` and `|`,
    //   so if a single extra genre is chosen we AND it with `,`; otherwise keep base genre).
    let with_genres_param: Option<String> = if kind == "anime" {
        let extra: Vec<u32> = user_genre_ids.into_iter().filter(|&g| g != 16).collect();
        if extra.len() == 1 {
            Some(format!("16,{}", extra[0]))
        } else {
            Some("16".to_string())
        }
    } else if kind == "documentary" {
        Some("99".to_string())
    } else if !user_genre_ids.is_empty() {
        let joined: Vec<String> = user_genre_ids.iter().map(|g| g.to_string()).collect();
        Some(joined.join("|"))
    } else {
        None
    };

    #[derive(Deserialize)]
    struct DiscResp {
        #[serde(default)]
        results: Vec<DiscItem>,
    }
    #[derive(Deserialize)]
    struct DiscItem {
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

    let build_url = |lang_opt: Option<&str>| -> String {
        let use_trending = sort_mode.eq_ignore_ascii_case("Trending")
            && with_genres_param.is_none()
            && lang_opt.is_none();

        if use_trending {
            format!("{TMDB_API_BASE}/trending/{media_type_str}/week?page={page}")
        } else {
            let today = chrono::Local::now().format("%Y-%m-%d").to_string();
            let sort_param = match sort_mode {
                "Top Rated" => "vote_average.desc&vote_count.gte=250",
                "New Releases" => {
                    if is_tv {
                        "first_air_date.desc&vote_count.gte=20"
                    } else {
                        "primary_release_date.desc&vote_count.gte=40"
                    }
                }
                _ => "popularity.desc",
            };
            let mut u = format!(
                "{TMDB_API_BASE}/discover/{media_type_str}?sort_by={sort_param}&page={page}&include_adult=false"
            );
            if sort_mode == "New Releases" {
                if is_tv {
                    u.push_str(&format!("&first_air_date.lte={today}"));
                } else {
                    u.push_str(&format!("&primary_release_date.lte={today}"));
                }
            }
            if let Some(ref gp) = with_genres_param {
                u.push_str(&format!("&with_genres={gp}"));
            }
            if let Some(lc) = lang_opt {
                u.push_str(&format!("&with_original_language={lc}"));
            }
            u
        }
    };

    let map_item = |hit: DiscItem| -> TmdbSearchResult {
        let title = hit.title.or(hit.name).unwrap_or_default();
        TmdbSearchResult {
            tmdb_id: hit.id,
            media_type: media_type_str.to_string(),
            title,
            overview: hit.overview,
            release_date: hit.release_date,
            first_air_date: hit.first_air_date,
            vote_average: hit.vote_average,
            poster_path: hit.poster_path,
            backdrop_path: hit.backdrop_path,
            original_language: hit.original_language,
        }
    };

    // Single request when 0 or 1 language is selected; concurrent blended fetch when 2+ languages are selected
    if lang_codes.len() <= 1 {
        let url = build_url(lang_codes.first().copied());
        let resp = send_tmdb_get(&client, &url, api_key).await?;
        if !resp.status().is_success() {
            return Err(anyhow::anyhow!("TMDB discover HTTP {}", resp.status()));
        }
        let parsed: DiscResp = resp.json().await?;
        return Ok(parsed.results.into_iter().map(map_item).collect());
    }

    let mut per_lang_lists: Vec<Vec<TmdbSearchResult>> = Vec::with_capacity(lang_codes.len());
    for lc in lang_codes {
        let url = build_url(Some(lc));
        if let Ok(resp) = send_tmdb_get(&client, &url, api_key).await {
            if resp.status().is_success() {
                if let Ok(parsed) = resp.json::<DiscResp>().await {
                    per_lang_lists.push(parsed.results.into_iter().map(map_item).collect());
                }
            }
        }
    }

    // Round-robin interleave & deduplicate so all selected languages are evenly represented
    let mut blended: Vec<TmdbSearchResult> = Vec::with_capacity(24);
    let mut seen_ids = std::collections::HashSet::new();
    let max_len = per_lang_lists.iter().map(|v| v.len()).max().unwrap_or(0);
    for idx in 0..max_len {
        for list in &per_lang_lists {
            if let Some(item) = list.get(idx) {
                if seen_ids.insert(item.tmdb_id) {
                    blended.push(item.clone());
                    if blended.len() >= 24 {
                        return Ok(blended);
                    }
                }
            }
        }
    }
    Ok(blended)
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

// T09: TMDB title and episode provider

#[derive(Debug, Clone)]
pub struct TmdbRecommendation {
    pub tmdb_id: u64,
    pub media_type: String,
    pub title: String,
    pub year: String,
    pub rating: String,
    pub poster_path: Option<String>,
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct TmdbMovieDetails {
    pub tmdb_id: u64,
    pub imdb_id: Option<String>,
    pub title: String,
    pub overview: String,
    pub release_date: Option<String>,
    pub vote_average: Option<f32>,
    pub poster_path: Option<String>,
    pub backdrop_path: Option<String>,
    pub original_language: Option<String>,
    pub genres: Vec<String>,
    pub trailer_url: Option<String>,
    pub recommendations: Vec<TmdbRecommendation>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct TmdbLastEpisode {
    #[serde(default)]
    pub season_number: u32,
    #[serde(default)]
    pub episode_number: u32,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub air_date: Option<String>,
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct TmdbSeriesDetails {
    pub tmdb_id: u64,
    pub imdb_id: Option<String>,
    pub name: String,
    pub overview: String,
    pub first_air_date: Option<String>,
    pub vote_average: Option<f32>,
    pub poster_path: Option<String>,
    pub backdrop_path: Option<String>,
    pub original_language: Option<String>,
    pub genres: Vec<String>,
    pub number_of_seasons: u32,
    pub number_of_episodes: u32,
    pub last_episode_to_air: Option<TmdbLastEpisode>,
    pub next_episode_to_air: Option<TmdbLastEpisode>,
    pub trailer_url: Option<String>,
    pub recommendations: Vec<TmdbRecommendation>,
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct TmdbEpisode {
    pub id: u64,
    pub name: String,
    pub overview: String,
    pub season_number: u32,
    pub episode_number: u32,
    pub air_date: Option<String>,
    pub vote_average: Option<f32>,
    pub still_path: Option<String>,
}

#[derive(Debug, Clone)]
#[allow(dead_code)]
pub struct TmdbSeason {
    pub season_number: u32,
    pub episodes: Vec<TmdbEpisode>,
}

#[allow(dead_code)]
pub async fn get_movie_imdb_id(
    api_key: &str,
    tmdb_id: u64,
) -> Result<Option<String>> {
    let api_key = api_key.trim();
    if api_key.is_empty() {
        return Err(anyhow::anyhow!("TMDB API key not configured"));
    }

    let client = Client::builder()
        .timeout(std::time::Duration::from_secs(12))
        .build()?;

    let url = format!("{TMDB_API_BASE}/movie/{tmdb_id}/external_ids");
    let resp = send_tmdb_get(&client, &url, api_key).await?;
    if !resp.status().is_success() {
        return Err(anyhow::anyhow!("TMDB external_ids HTTP {}", resp.status()));
    }

    #[derive(Deserialize)]
    struct ExternalIds {
        imdb_id: Option<String>,
    }

    let ids: ExternalIds = resp.json().await?;
    Ok(ids.imdb_id)
}

#[allow(dead_code)]
pub async fn get_series_external_ids(
    api_key: &str,
    tmdb_id: u64,
) -> Result<(Option<String>, Option<String>)> {
    let api_key = api_key.trim();
    if api_key.is_empty() {
        return Err(anyhow::anyhow!("TMDB API key not configured"));
    }

    let client = Client::builder()
        .timeout(std::time::Duration::from_secs(12))
        .build()?;

    let url = format!("{TMDB_API_BASE}/tv/{tmdb_id}/external_ids");
    let resp = send_tmdb_get(&client, &url, api_key).await?;
    if !resp.status().is_success() {
        return Err(anyhow::anyhow!("TMDB external_ids HTTP {}", resp.status()));
    }

    #[derive(Deserialize)]
    struct ExternalIds {
        imdb_id: Option<String>,
        tvdb_id: Option<u64>,
    }

    let ids: ExternalIds = resp.json().await?;
    Ok((ids.imdb_id, ids.tvdb_id.map(|v| v.to_string())))
}

#[allow(dead_code)]
pub async fn get_movie_details(
    api_key: &str,
    tmdb_id: u64,
) -> Result<TmdbMovieDetails> {
    let api_key = api_key.trim();
    if api_key.is_empty() {
        return Err(anyhow::anyhow!("TMDB API key not configured"));
    }

    let client = Client::builder()
        .timeout(std::time::Duration::from_secs(12))
        .build()?;

    let url = format!("{TMDB_API_BASE}/movie/{tmdb_id}?append_to_response=external_ids,videos,recommendations");
    let resp = send_tmdb_get(&client, &url, api_key).await?;
    if !resp.status().is_success() {
        return Err(anyhow::anyhow!("TMDB movie details HTTP {}", resp.status()));
    }

    #[derive(Deserialize)]
    struct VideoObj {
        #[serde(default)]
        key: String,
        #[serde(default)]
        site: String,
        #[serde(default, rename = "type")]
        kind: String,
    }
    #[derive(Deserialize)]
    struct VideosWrap {
        #[serde(default)]
        results: Vec<VideoObj>,
    }
    #[derive(Deserialize)]
    struct RecObj {
        id: u64,
        #[serde(default)]
        title: Option<String>,
        #[serde(default)]
        name: Option<String>,
        #[serde(default)]
        release_date: Option<String>,
        #[serde(default)]
        first_air_date: Option<String>,
        #[serde(default)]
        vote_average: Option<f32>,
        #[serde(default)]
        poster_path: Option<String>,
    }
    #[derive(Deserialize)]
    struct RecsWrap {
        #[serde(default)]
        results: Vec<RecObj>,
    }
    #[derive(Deserialize)]
    struct MovieDetailResp {
        id: u64,
        title: String,
        #[serde(default)]
        overview: String,
        #[serde(default)]
        release_date: Option<String>,
        #[serde(default)]
        vote_average: Option<f32>,
        #[serde(default)]
        poster_path: Option<String>,
        #[serde(default)]
        backdrop_path: Option<String>,
        #[serde(default)]
        original_language: Option<String>,
        #[serde(default)]
        genres: Vec<GenreObj>,
        #[serde(default)]
        external_ids: Option<ExternalIds>,
        #[serde(default)]
        videos: Option<VideosWrap>,
        #[serde(default)]
        recommendations: Option<RecsWrap>,
    }

    #[derive(Deserialize)]
    struct ExternalIds {
        imdb_id: Option<String>,
    }

    let det: MovieDetailResp = resp.json().await?;
    let imdb_id = det.external_ids.and_then(|e| e.imdb_id);
    let trailer_url = det.videos.and_then(|v| {
        v.results
            .iter()
            .find(|x| x.site.eq_ignore_ascii_case("YouTube") && x.kind.eq_ignore_ascii_case("Trailer"))
            .or_else(|| v.results.iter().find(|x| x.site.eq_ignore_ascii_case("YouTube") && x.kind.eq_ignore_ascii_case("Teaser")))
            .filter(|x| !x.key.is_empty())
            .map(|x| format!("https://www.youtube.com/watch?v={}", x.key))
    });
    let recommendations = det
        .recommendations
        .map(|r| {
            r.results
                .into_iter()
                .take(10)
                .map(|item| {
                    let title = item.title.or(item.name).unwrap_or_default();
                    let year = item
                        .release_date
                        .or(item.first_air_date)
                        .and_then(|d| d.get(..4).map(|s| s.to_string()))
                        .unwrap_or_default();
                    let rating = item
                        .vote_average
                        .filter(|v| *v > 0.0)
                        .map(|v| format!("{v:.1}"))
                        .unwrap_or_default();
                    TmdbRecommendation {
                        tmdb_id: item.id,
                        media_type: "movie".to_string(),
                        title,
                        year,
                        rating,
                        poster_path: item.poster_path,
                    }
                })
                .collect()
        })
        .unwrap_or_default();

    Ok(TmdbMovieDetails {
        tmdb_id: det.id,
        imdb_id,
        title: det.title,
        overview: det.overview,
        release_date: det.release_date,
        vote_average: det.vote_average,
        poster_path: det.poster_path,
        backdrop_path: det.backdrop_path,
        original_language: det.original_language,
        genres: det.genres.into_iter().map(|g| g.name).collect(),
        trailer_url,
        recommendations,
    })
}

#[allow(dead_code)]
pub async fn get_series_details(
    api_key: &str,
    tmdb_id: u64,
) -> Result<TmdbSeriesDetails> {
    let api_key = api_key.trim();
    if api_key.is_empty() {
        return Err(anyhow::anyhow!("TMDB API key not configured"));
    }

    let client = Client::builder()
        .timeout(std::time::Duration::from_secs(12))
        .build()?;

    let url = format!("{TMDB_API_BASE}/tv/{tmdb_id}?append_to_response=external_ids,videos,recommendations");
    let resp = send_tmdb_get(&client, &url, api_key).await?;
    if !resp.status().is_success() {
        return Err(anyhow::anyhow!("TMDB series details HTTP {}", resp.status()));
    }

    #[derive(Deserialize)]
    struct VideoObj {
        #[serde(default)]
        key: String,
        #[serde(default)]
        site: String,
        #[serde(default, rename = "type")]
        kind: String,
    }
    #[derive(Deserialize)]
    struct VideosWrap {
        #[serde(default)]
        results: Vec<VideoObj>,
    }
    #[derive(Deserialize)]
    struct RecObj {
        id: u64,
        #[serde(default)]
        name: Option<String>,
        #[serde(default)]
        title: Option<String>,
        #[serde(default)]
        first_air_date: Option<String>,
        #[serde(default)]
        release_date: Option<String>,
        #[serde(default)]
        vote_average: Option<f32>,
        #[serde(default)]
        poster_path: Option<String>,
    }
    #[derive(Deserialize)]
    struct RecsWrap {
        #[serde(default)]
        results: Vec<RecObj>,
    }
    #[derive(Deserialize)]
    struct SeriesDetailResp {
        id: u64,
        name: String,
        #[serde(default)]
        overview: String,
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
        genres: Vec<GenreObj>,
        #[serde(default)]
        number_of_seasons: Option<u32>,
        #[serde(default)]
        number_of_episodes: Option<u32>,
        #[serde(default)]
        last_episode_to_air: Option<TmdbLastEpisode>,
        #[serde(default)]
        next_episode_to_air: Option<TmdbLastEpisode>,
        #[serde(default)]
        external_ids: Option<ExternalIds>,
        #[serde(default)]
        videos: Option<VideosWrap>,
        #[serde(default)]
        recommendations: Option<RecsWrap>,
    }

    #[derive(Deserialize)]
    struct ExternalIds {
        imdb_id: Option<String>,
    }

    let det: SeriesDetailResp = resp.json().await?;
    let imdb_id = det.external_ids.and_then(|e| e.imdb_id);
    let trailer_url = det.videos.and_then(|v| {
        v.results
            .iter()
            .find(|x| x.site.eq_ignore_ascii_case("YouTube") && x.kind.eq_ignore_ascii_case("Trailer"))
            .or_else(|| v.results.iter().find(|x| x.site.eq_ignore_ascii_case("YouTube") && x.kind.eq_ignore_ascii_case("Teaser")))
            .filter(|x| !x.key.is_empty())
            .map(|x| format!("https://www.youtube.com/watch?v={}", x.key))
    });
    let recommendations = det
        .recommendations
        .map(|r| {
            r.results
                .into_iter()
                .take(10)
                .map(|item| {
                    let title = item.name.or(item.title).unwrap_or_default();
                    let year = item
                        .first_air_date
                        .or(item.release_date)
                        .and_then(|d| d.get(..4).map(|s| s.to_string()))
                        .unwrap_or_default();
                    let rating = item
                        .vote_average
                        .filter(|v| *v > 0.0)
                        .map(|v| format!("{v:.1}"))
                        .unwrap_or_default();
                    TmdbRecommendation {
                        tmdb_id: item.id,
                        media_type: "tv".to_string(),
                        title,
                        year,
                        rating,
                        poster_path: item.poster_path,
                    }
                })
                .collect()
        })
        .unwrap_or_default();

    Ok(TmdbSeriesDetails {
        tmdb_id: det.id,
        imdb_id,
        name: det.name,
        overview: det.overview,
        first_air_date: det.first_air_date,
        vote_average: det.vote_average,
        poster_path: det.poster_path,
        backdrop_path: det.backdrop_path,
        original_language: det.original_language,
        genres: det.genres.into_iter().map(|g| g.name).collect(),
        number_of_seasons: det.number_of_seasons.unwrap_or(0),
        number_of_episodes: det.number_of_episodes.unwrap_or(0),
        last_episode_to_air: det.last_episode_to_air,
        next_episode_to_air: det.next_episode_to_air,
        trailer_url,
        recommendations,
    })
}

#[allow(dead_code)]
pub async fn get_season_episodes(
    api_key: &str,
    tmdb_id: u64,
    season_number: u32,
) -> Result<TmdbSeason> {
    let api_key = api_key.trim();
    if api_key.is_empty() {
        return Err(anyhow::anyhow!("TMDB API key not configured"));
    }

    let client = Client::builder()
        .timeout(std::time::Duration::from_secs(12))
        .build()?;

    let url = format!("{TMDB_API_BASE}/tv/{tmdb_id}/season/{season_number}");
    let resp = send_tmdb_get(&client, &url, api_key).await?;
    if !resp.status().is_success() {
        return Err(anyhow::anyhow!("TMDB season HTTP {}", resp.status()));
    }

    #[derive(Deserialize)]
    struct SeasonResp {
        #[serde(default)]
        episodes: Vec<EpisodeResp>,
    }

    #[derive(Deserialize)]
    struct EpisodeResp {
        id: u64,
        #[serde(default)]
        name: String,
        #[serde(default)]
        overview: String,
        #[serde(default)]
        season_number: u32,
        #[serde(default)]
        episode_number: u32,
        #[serde(default)]
        air_date: Option<String>,
        #[serde(default)]
        vote_average: Option<f32>,
        #[serde(default)]
        still_path: Option<String>,
    }

    let season: SeasonResp = resp.json().await?;
    let episodes = season
        .episodes
        .into_iter()
        .map(|ep| TmdbEpisode {
            id: ep.id,
            name: ep.name,
            overview: ep.overview,
            season_number: ep.season_number,
            episode_number: ep.episode_number,
            air_date: ep.air_date,
            vote_average: ep.vote_average,
            still_path: ep.still_path,
        })
        .collect();

    Ok(TmdbSeason {
        season_number,
        episodes,
    })
}

#[cfg(test)]
mod torrent_details_tests {
    use super::*;

    #[test]
    fn test_movie_details_creation() {
        let details = TmdbMovieDetails {
            tmdb_id: 12345,
            imdb_id: Some("tt1234567".to_string()),
            title: "Test Movie".to_string(),
            overview: "Test overview".to_string(),
            release_date: Some("2023-01-01".to_string()),
            vote_average: Some(8.5),
            poster_path: Some("/poster.jpg".to_string()),
            backdrop_path: Some("/backdrop.jpg".to_string()),
            original_language: Some("en".to_string()),
            genres: vec!["Action".to_string(), "Drama".to_string()],
            trailer_url: None,
            recommendations: vec![],
        };

        assert_eq!(details.tmdb_id, 12345);
        assert_eq!(details.imdb_id, Some("tt1234567".to_string()));
        assert_eq!(details.title, "Test Movie");
        assert_eq!(details.genres.len(), 2);
    }

    #[test]
    fn test_series_details_creation() {
        let details = TmdbSeriesDetails {
            tmdb_id: 12345,
            imdb_id: Some("tt1234567".to_string()),
            name: "Test Series".to_string(),
            overview: "Test overview".to_string(),
            first_air_date: Some("2023-01-01".to_string()),
            vote_average: Some(8.5),
            poster_path: Some("/poster.jpg".to_string()),
            backdrop_path: Some("/backdrop.jpg".to_string()),
            original_language: Some("en".to_string()),
            genres: vec!["Drama".to_string()],
            number_of_seasons: 3,
            number_of_episodes: 30,
            last_episode_to_air: None,
            next_episode_to_air: None,
            trailer_url: None,
            recommendations: vec![],
        };

        assert_eq!(details.tmdb_id, 12345);
        assert_eq!(details.imdb_id, Some("tt1234567".to_string()));
        assert_eq!(details.number_of_seasons, 3);
        assert_eq!(details.number_of_episodes, 30);
    }

    #[test]
    fn test_episode_creation() {
        let episode = TmdbEpisode {
            id: 999,
            name: "Pilot".to_string(),
            overview: "First episode".to_string(),
            season_number: 1,
            episode_number: 1,
            air_date: Some("2023-01-01".to_string()),
            vote_average: Some(8.0),
            still_path: Some("/still.jpg".to_string()),
        };

        assert_eq!(episode.id, 999);
        assert_eq!(episode.season_number, 1);
        assert_eq!(episode.episode_number, 1);
    }

    #[test]
    fn test_season_creation() {
        let season = TmdbSeason {
            season_number: 0, // Specials
            episodes: vec![
                TmdbEpisode {
                    id: 1,
                    name: "Special 1".to_string(),
                    overview: "".to_string(),
                    season_number: 0,
                    episode_number: 1,
                    air_date: None,
                    vote_average: None,
                    still_path: None,
                },
            ],
        };

        assert_eq!(season.season_number, 0);
        assert_eq!(season.episodes.len(), 1);
    }
}

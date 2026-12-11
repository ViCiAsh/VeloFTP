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

pub async fn enrich_missing_tmdb(storage: &Storage, api_key: &str, items: &[MediaItem]) -> usize {
    let api_key = api_key.trim();
    if api_key.is_empty() {
        return 0;
    }

    let client = match Client::builder().build() {
        Ok(c) => c,
        Err(_) => return 0,
    };

    let mut seen_keys = std::collections::HashSet::new();
    let mut updated = 0usize;

    for item in items {
        let Some(key) = item.tmdb_key.as_deref() else {
            continue;
        };
        if !seen_keys.insert(key.to_string()) {
            continue;
        }
        if let Ok(Some(_)) = storage.get_tmdb(key) {
            continue;
        }

        match fetch_and_cache(&client, storage, api_key, key, item).await {
            Ok(true) => updated += 1,
            Ok(false) => {}
            Err(e) => warn!("TMDB fetch failed for '{}': {e:#}", item.title),
        }
    }

    updated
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

    let poster_local_path = match hit.poster_path.as_deref() {
        Some(p) => {
            let dest = storage.posters_dir().join(format!("{safe_key}_poster.jpg"));
            download_image(client, &format!("{TMDB_IMG_BASE}/w342{p}"), &dest).await
        }
        None => None,
    };

    let backdrop_local_path = match hit.backdrop_path.as_deref() {
        Some(p) => {
            let dest = storage.posters_dir().join(format!("{safe_key}_backdrop.jpg"));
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

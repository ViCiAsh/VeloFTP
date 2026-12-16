use crate::storage::Storage;
use anyhow::{anyhow, Context, Result};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::time::Duration;
use tracing::{debug, info, warn};

const TRAKT_API_BASE: &str = "https://api.trakt.tv";

#[derive(Debug, Clone, Deserialize)]
pub struct DeviceCodeResponse {
    pub device_code: String,
    pub user_code: String,
    pub verification_url: String,
    pub expires_in: u64,
    pub interval: u64,
}

#[derive(Debug, Clone, Deserialize)]
pub struct TokenResponse {
    pub access_token: String,
    pub refresh_token: String,
    pub expires_in: i64,
    #[serde(default)]
    pub created_at: i64,
}

#[derive(Debug, Clone)]
pub enum DevicePollStatus {
    Pending,
    SlowDown,
    Authorized(TokenResponse),
    Denied,
    Expired,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScrobbleAction {
    Start,
    Pause,
    Stop,
}

impl ScrobbleAction {
    fn endpoint(self) -> &'static str {
        match self {
            ScrobbleAction::Start => "scrobble/start",
            ScrobbleAction::Pause => "scrobble/pause",
            ScrobbleAction::Stop => "scrobble/stop",
        }
    }
}

#[derive(Debug, Clone)]
pub enum TraktMediaTarget {
    Movie {
        tmdb_id: Option<u64>,
        imdb_id: Option<String>,
        title: String,
        year: Option<u32>,
    },
    Episode {
        show_tmdb_id: Option<u64>,
        show_imdb_id: Option<String>,
        show_title: String,
        show_year: Option<u32>,
        season: u32,
        episode: u32,
    },
    ShowAll {
        show_tmdb_id: Option<u64>,
        show_imdb_id: Option<String>,
        show_title: String,
        show_year: Option<u32>,
    },
    ShowEpisodeRange {
        show_tmdb_id: Option<u64>,
        show_imdb_id: Option<String>,
        show_title: String,
        show_year: Option<u32>,
        season: u32,
        episodes: Vec<u32>,
    },
}

#[derive(Debug, Clone, Default)]
pub struct TraktWatchedPull {
    pub movie_tmdb_ids: HashSet<u64>,
    pub movie_imdb_ids: HashSet<String>,
    /// (show_tmdb_id, season, episode)
    pub episode_tmdb_keys: HashSet<(u64, u32, u32)>,
    /// (show_imdb_id, season, episode)
    pub episode_imdb_keys: HashSet<(String, u32, u32)>,
}

pub fn build_http_client() -> Result<Client> {
    Client::builder()
        .timeout(Duration::from_secs(15))
        .user_agent(format!("VeloFTP/{}", env!("CARGO_PKG_VERSION")))
        .build()
        .context("Failed to build Trakt HTTP client")
}

fn apply_trakt_headers(
    req: reqwest::RequestBuilder,
    client_id: &str,
    access_token: Option<&str>,
) -> reqwest::RequestBuilder {
    let mut r = req
        .header("Content-Type", "application/json")
        .header("trakt-api-version", "2")
        .header("trakt-api-key", client_id.trim());
    if let Some(tok) = access_token {
        if !tok.trim().is_empty() {
            r = r.bearer_auth(tok.trim());
        }
    }
    r
}

pub async fn request_device_code(client: &Client, client_id: &str) -> Result<DeviceCodeResponse> {
    let cid = client_id.trim();
    if cid.is_empty() {
        return Err(anyhow!("Trakt Client ID is required"));
    }
    let url = format!("{TRAKT_API_BASE}/oauth/device/code");
    let resp = apply_trakt_headers(client.post(&url), cid, None)
        .json(&json!({ "client_id": cid }))
        .send()
        .await
        .context("Failed to contact Trakt API")?;

    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        return Err(anyhow!("Trakt device code error (HTTP {status}): {body}"));
    }

    resp.json::<DeviceCodeResponse>()
        .await
        .context("Failed to parse Trakt device code response")
}

pub async fn poll_device_token(
    client: &Client,
    client_id: &str,
    client_secret: &str,
    device_code: &str,
) -> Result<DevicePollStatus> {
    let url = format!("{TRAKT_API_BASE}/oauth/device/token");
    let resp = apply_trakt_headers(client.post(&url), client_id, None)
        .json(&json!({
            "code": device_code,
            "client_id": client_id.trim(),
            "client_secret": client_secret.trim(),
        }))
        .send()
        .await
        .context("Failed to poll Trakt token endpoint")?;

    match resp.status().as_u16() {
        200 => {
            let tok = resp
                .json::<TokenResponse>()
                .await
                .context("Failed to parse Trakt token response")?;
            Ok(DevicePollStatus::Authorized(tok))
        }
        400 => Ok(DevicePollStatus::Pending),
        429 => Ok(DevicePollStatus::SlowDown),
        418 => Ok(DevicePollStatus::Denied),
        404 | 409 | 410 => Ok(DevicePollStatus::Expired),
        code => {
            let body = resp.text().await.unwrap_or_default();
            Err(anyhow!("Unexpected Trakt poll HTTP {code}: {body}"))
        }
    }
}

pub async fn refresh_access_token(
    client: &Client,
    client_id: &str,
    client_secret: &str,
    refresh_token: &str,
) -> Result<TokenResponse> {
    let url = format!("{TRAKT_API_BASE}/oauth/token");
    let resp = apply_trakt_headers(client.post(&url), client_id, None)
        .json(&json!({
            "refresh_token": refresh_token.trim(),
            "client_id": client_id.trim(),
            "client_secret": client_secret.trim(),
            "redirect_uri": "urn:ietf:wg:oauth:2.0:oob",
            "grant_type": "refresh_token",
        }))
        .send()
        .await
        .context("Failed to refresh Trakt access token")?;

    if !resp.status().is_success() {
        return Err(anyhow!(
            "Trakt token refresh failed with HTTP {}",
            resp.status()
        ));
    }

    resp.json::<TokenResponse>()
        .await
        .context("Failed to parse Trakt refreshed token")
}

pub async fn fetch_username(
    client: &Client,
    client_id: &str,
    access_token: &str,
) -> Result<String> {
    let url = format!("{TRAKT_API_BASE}/users/settings");
    let resp = apply_trakt_headers(client.get(&url), client_id, Some(access_token))
        .send()
        .await
        .context("Failed to fetch Trakt user settings")?;

    if !resp.status().is_success() {
        return Err(anyhow!("Trakt /users/settings HTTP {}", resp.status()));
    }

    #[derive(Deserialize)]
    struct UserObj {
        username: String,
    }
    #[derive(Deserialize)]
    struct SettingsResp {
        user: UserObj,
    }

    let parsed = resp
        .json::<SettingsResp>()
        .await
        .context("Failed to parse Trakt user settings")?;
    Ok(parsed.user.username)
}

/// Returns `(client_id, valid_access_token)` if Trakt is connected & scrobbling is enabled
/// (or regardless of scrobble toggle when `require_scrobble_enabled == false`).
/// Automatically refreshes the token if within 1 hour of expiry.
pub async fn ensure_valid_credentials(
    client: &Client,
    storage: &Storage,
    require_scrobble_enabled: bool,
) -> Result<Option<(String, String)>> {
    let mut settings = storage.get_settings().unwrap_or_default();
    if require_scrobble_enabled && !settings.trakt_scrobble_enabled {
        return Ok(None);
    }
    if settings.trakt_client_id.trim().is_empty() || settings.trakt_access_token.trim().is_empty() {
        return Ok(None);
    }

    let now = chrono::Utc::now().timestamp();
    if settings.trakt_token_expires_at > 0
        && now + 3600 >= settings.trakt_token_expires_at
        && !settings.trakt_refresh_token.trim().is_empty()
        && !settings.trakt_client_secret.trim().is_empty()
    {
        info!("Refreshing expiring Trakt access token");
        match refresh_access_token(
            client,
            &settings.trakt_client_id,
            &settings.trakt_client_secret,
            &settings.trakt_refresh_token,
        )
        .await
        {
            Ok(tok) => {
                let base = if tok.created_at > 0 { tok.created_at } else { now };
                settings.trakt_access_token = tok.access_token;
                settings.trakt_refresh_token = tok.refresh_token;
                settings.trakt_token_expires_at = base + tok.expires_in;
                let _ = storage.save_settings(&settings);
            }
            Err(e) => {
                warn!("Trakt token refresh failed: {e:#}");
            }
        }
    }

    Ok(Some((
        settings.trakt_client_id,
        settings.trakt_access_token,
    )))
}

fn build_ids_object(tmdb_id: Option<u64>, imdb_id: Option<&str>) -> Option<Value> {
    let mut map = serde_json::Map::new();
    if let Some(id) = tmdb_id.filter(|&id| id > 0) {
        map.insert("tmdb".to_string(), json!(id));
    }
    if let Some(imdb) = imdb_id.map(|s| s.trim()).filter(|s| s.starts_with("tt")) {
        map.insert("imdb".to_string(), json!(imdb));
    }
    if map.is_empty() {
        None
    } else {
        Some(Value::Object(map))
    }
}

fn build_media_object(
    tmdb_id: Option<u64>,
    imdb_id: Option<&str>,
    title: &str,
    year: Option<u32>,
) -> Value {
    let mut map = serde_json::Map::new();
    if let Some(ids) = build_ids_object(tmdb_id, imdb_id) {
        map.insert("ids".to_string(), ids);
    }
    if !title.trim().is_empty() {
        map.insert("title".to_string(), json!(title.trim()));
    }
    if let Some(y) = year.filter(|&y| y > 1800) {
        map.insert("year".to_string(), json!(y));
    }
    Value::Object(map)
}

pub fn build_scrobble_payload(target: &TraktMediaTarget, progress_pct: f64) -> Option<Value> {
    let progress = progress_pct.clamp(0.0, 100.0);
    let app_version = env!("CARGO_PKG_VERSION");

    match target {
        TraktMediaTarget::Movie {
            tmdb_id,
            imdb_id,
            title,
            year,
        } => {
            let movie = build_media_object(*tmdb_id, imdb_id.as_deref(), title, *year);
            Some(json!({
                "movie": movie,
                "progress": progress,
                "app_version": app_version,
            }))
        }
        TraktMediaTarget::Episode {
            show_tmdb_id,
            show_imdb_id,
            show_title,
            show_year,
            season,
            episode,
        } => {
            let show = build_media_object(*show_tmdb_id, show_imdb_id.as_deref(), show_title, *show_year);
            Some(json!({
                "show": show,
                "episode": {
                    "season": season,
                    "number": episode,
                },
                "progress": progress,
                "app_version": app_version,
            }))
        }
        _ => None,
    }
}

pub fn build_sync_history_payload(target: &TraktMediaTarget) -> Option<Value> {
    match target {
        TraktMediaTarget::Movie {
            tmdb_id,
            imdb_id,
            title,
            year,
        } => {
            let movie = build_media_object(*tmdb_id, imdb_id.as_deref(), title, *year);
            Some(json!({ "movies": [movie] }))
        }
        TraktMediaTarget::Episode {
            show_tmdb_id,
            show_imdb_id,
            show_title,
            show_year,
            season,
            episode,
        } => {
            let mut show =
                build_media_object(*show_tmdb_id, show_imdb_id.as_deref(), show_title, *show_year);
            if let Some(obj) = show.as_object_mut() {
                obj.insert(
                    "seasons".to_string(),
                    json!([{
                        "number": season,
                        "episodes": [{ "number": episode }]
                    }]),
                );
            }
            Some(json!({ "shows": [show] }))
        }
        TraktMediaTarget::ShowAll {
            show_tmdb_id,
            show_imdb_id,
            show_title,
            show_year,
        } => {
            let show =
                build_media_object(*show_tmdb_id, show_imdb_id.as_deref(), show_title, *show_year);
            Some(json!({ "shows": [show] }))
        }
        TraktMediaTarget::ShowEpisodeRange {
            show_tmdb_id,
            show_imdb_id,
            show_title,
            show_year,
            season,
            episodes,
        } => {
            if episodes.is_empty() {
                return None;
            }
            let ep_objs: Vec<Value> = episodes.iter().map(|n| json!({ "number": n })).collect();
            let mut show =
                build_media_object(*show_tmdb_id, show_imdb_id.as_deref(), show_title, *show_year);
            if let Some(obj) = show.as_object_mut() {
                obj.insert(
                    "seasons".to_string(),
                    json!([{
                        "number": season,
                        "episodes": ep_objs
                    }]),
                );
            }
            Some(json!({ "shows": [show] }))
        }
    }
}

pub async fn send_scrobble(
    storage: &Storage,
    action: ScrobbleAction,
    target: &TraktMediaTarget,
    progress_pct: f64,
) -> Result<()> {
    let client = build_http_client()?;
    let Some((client_id, access_token)) = ensure_valid_credentials(&client, storage, true).await?
    else {
        return Ok(());
    };
    let Some(payload) = build_scrobble_payload(target, progress_pct) else {
        return Ok(());
    };

    let url = format!("{TRAKT_API_BASE}/{}", action.endpoint());
    let resp = apply_trakt_headers(client.post(&url), &client_id, Some(&access_token))
        .json(&payload)
        .send()
        .await
        .context("Trakt scrobble request failed")?;

    if !resp.status().is_success() {
        let code = resp.status();
        let body = resp.text().await.unwrap_or_default();
        warn!("Trakt {:?} returned HTTP {code}: {body}", action);
    } else {
        debug!("Trakt {:?} succeeded ({:.1}%)", action, progress_pct);
    }
    Ok(())
}

pub async fn sync_watched(
    storage: &Storage,
    target: &TraktMediaTarget,
    watched: bool,
) -> Result<()> {
    let client = build_http_client()?;
    let Some((client_id, access_token)) = ensure_valid_credentials(&client, storage, true).await?
    else {
        return Ok(());
    };
    let Some(payload) = build_sync_history_payload(target) else {
        return Ok(());
    };

    let endpoint = if watched {
        "sync/history"
    } else {
        "sync/history/remove"
    };
    let url = format!("{TRAKT_API_BASE}/{endpoint}");
    let resp = apply_trakt_headers(client.post(&url), &client_id, Some(&access_token))
        .json(&payload)
        .send()
        .await
        .context("Trakt sync/history request failed")?;

    if !resp.status().is_success() {
        let code = resp.status();
        let body = resp.text().await.unwrap_or_default();
        warn!("Trakt {endpoint} returned HTTP {code}: {body}");
    } else {
        debug!("Trakt {endpoint} succeeded");
    }
    Ok(())
}

#[derive(Debug, Deserialize, Serialize)]
struct TraktIds {
    #[serde(default)]
    tmdb: Option<u64>,
    #[serde(default)]
    imdb: Option<String>,
}

#[derive(Debug, Deserialize)]
struct WatchedMovieEntry {
    movie: TraktEntity,
}

#[derive(Debug, Deserialize)]
struct TraktEntity {
    ids: TraktIds,
}

#[derive(Debug, Deserialize)]
struct WatchedShowEntry {
    show: TraktEntity,
    #[serde(default)]
    seasons: Vec<WatchedSeasonEntry>,
}

#[derive(Debug, Deserialize)]
struct WatchedSeasonEntry {
    number: u32,
    #[serde(default)]
    episodes: Vec<WatchedEpisodeEntry>,
}

#[derive(Debug, Deserialize)]
struct WatchedEpisodeEntry {
    number: u32,
}

pub async fn pull_watched_history(storage: &Storage) -> Result<TraktWatchedPull> {
    let client = build_http_client()?;
    let Some((client_id, access_token)) = ensure_valid_credentials(&client, storage, false).await?
    else {
        return Err(anyhow!("Trakt is not connected"));
    };

    let mut out = TraktWatchedPull::default();

    // 1. Watched movies
    let movies_url = format!("{TRAKT_API_BASE}/sync/watched/movies");
    let m_resp = apply_trakt_headers(client.get(&movies_url), &client_id, Some(&access_token))
        .send()
        .await
        .context("Failed to fetch Trakt watched movies")?;
    if !m_resp.status().is_success() {
        return Err(anyhow!(
            "Trakt watched movies failed with HTTP {}",
            m_resp.status()
        ));
    }
    let movies: Vec<WatchedMovieEntry> = m_resp.json().await.unwrap_or_default();
    for entry in movies {
        if let Some(tmdb) = entry.movie.ids.tmdb {
            out.movie_tmdb_ids.insert(tmdb);
        }
        if let Some(imdb) = entry.movie.ids.imdb.filter(|s| !s.is_empty()) {
            out.movie_imdb_ids.insert(imdb);
        }
    }

    // 2. Watched shows & episodes
    let shows_url = format!("{TRAKT_API_BASE}/sync/watched/shows");
    let s_resp = apply_trakt_headers(client.get(&shows_url), &client_id, Some(&access_token))
        .send()
        .await
        .context("Failed to fetch Trakt watched shows")?;
    if !s_resp.status().is_success() {
        return Err(anyhow!(
            "Trakt watched shows failed with HTTP {}",
            s_resp.status()
        ));
    }
    let shows: Vec<WatchedShowEntry> = s_resp.json().await.unwrap_or_default();
    for entry in shows {
        let tmdb_opt = entry.show.ids.tmdb;
        let imdb_opt = entry.show.ids.imdb.filter(|s| !s.is_empty());
        for s in entry.seasons {
            for ep in s.episodes {
                if let Some(tmdb) = tmdb_opt {
                    out.episode_tmdb_keys.insert((tmdb, s.number, ep.number));
                }
                if let Some(ref imdb) = imdb_opt {
                    out.episode_imdb_keys
                        .insert((imdb.clone(), s.number, ep.number));
                }
            }
        }
    }

    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_scrobble_payload_movie_with_ids() {
        let target = TraktMediaTarget::Movie {
            tmdb_id: Some(693134),
            imdb_id: Some("tt15239678".to_string()),
            title: "Dune: Part Two".to_string(),
            year: Some(2024),
        };
        let payload = build_scrobble_payload(&target, 85.5).unwrap();
        assert_eq!(payload["movie"]["ids"]["tmdb"], 693134);
        assert_eq!(payload["movie"]["ids"]["imdb"], "tt15239678");
        assert_eq!(payload["movie"]["title"], "Dune: Part Two");
        assert_eq!(payload["progress"], 85.5);
    }

    #[test]
    fn test_scrobble_payload_episode_title_fallback() {
        let target = TraktMediaTarget::Episode {
            show_tmdb_id: None,
            show_imdb_id: None,
            show_title: "Renegade Immortal".to_string(),
            show_year: Some(2023),
            season: 1,
            episode: 5,
        };
        let payload = build_scrobble_payload(&target, 42.0).unwrap();
        assert!(payload["show"].get("ids").is_none());
        assert_eq!(payload["show"]["title"], "Renegade Immortal");
        assert_eq!(payload["show"]["year"], 2023);
        assert_eq!(payload["episode"]["season"], 1);
        assert_eq!(payload["episode"]["number"], 5);
    }

    #[test]
    fn test_sync_history_episode_range_payload() {
        let target = TraktMediaTarget::ShowEpisodeRange {
            show_tmdb_id: Some(12345),
            show_imdb_id: None,
            show_title: "Test Show".to_string(),
            show_year: None,
            season: 2,
            episodes: vec![1, 2, 3],
        };
        let payload = build_sync_history_payload(&target).unwrap();
        let eps = payload["shows"][0]["seasons"][0]["episodes"]
            .as_array()
            .unwrap();
        assert_eq!(eps.len(), 3);
        assert_eq!(eps[2]["number"], 3);
    }
}

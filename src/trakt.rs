use crate::storage::Storage;
use anyhow::{anyhow, Context, Result};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::time::Duration;
use tracing::{debug, info, warn};

const TRAKT_API_BASE: &str = "https://api.trakt.tv";
const TRAKT_AUTH_BASE: &str = "https://auth.trakt.tv";
pub const TRAKT_PKCE_REDIRECT_URI: &str = "http://127.0.0.1:47392/callback";
pub const TRAKT_PKCE_BIND_ADDR: &str = "127.0.0.1:47392";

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

#[derive(Debug, Clone)]
pub struct TraktWatchedMovieItem {
    pub tmdb_id: Option<u64>,
    pub imdb_id: Option<String>,
    pub title: String,
    pub year: Option<u32>,
}

#[derive(Debug, Clone)]
pub struct TraktWatchedShowItem {
    pub tmdb_id: Option<u64>,
    pub imdb_id: Option<String>,
    pub title: String,
    pub year: Option<u32>,
    /// (season_number, watched_episode_numbers)
    #[allow(dead_code)]
    pub seasons: Vec<(u32, Vec<u32>)>,
}

#[derive(Debug, Clone, Default)]
pub struct TraktWatchedPull {
    pub movie_tmdb_ids: HashSet<u64>,
    pub movie_imdb_ids: HashSet<String>,
    /// Fully-watched show TMDB IDs (all aired non-special seasons completed)
    pub show_watched_tmdb_ids: HashSet<u64>,
    /// (show_tmdb_id, season, episode)
    pub episode_tmdb_keys: HashSet<(u64, u32, u32)>,
    /// (show_imdb_id, season, episode)
    pub episode_imdb_keys: HashSet<(String, u32, u32)>,
    pub movies: Vec<TraktWatchedMovieItem>,
    pub shows: Vec<TraktWatchedShowItem>,
}

impl TraktMediaTarget {
    pub fn display_label(&self) -> String {
        match self {
            TraktMediaTarget::Movie { title, .. } => title.clone(),
            TraktMediaTarget::Episode {
                show_title,
                season,
                episode,
                ..
            } => format!("{show_title} S{season:02}E{episode:02}"),
            TraktMediaTarget::ShowAll { show_title, .. }
            | TraktMediaTarget::ShowEpisodeRange { show_title, .. } => show_title.clone(),
        }
    }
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

pub fn generate_pkce_pair() -> (String, String) {
    // 64 hex chars from two v4 UUIDs (valid RFC 7636 verifier: 43..=128 chars from [A-Za-z0-9-._~])
    let u1 = uuid::Uuid::new_v4().simple().to_string();
    let u2 = uuid::Uuid::new_v4().simple().to_string();
    let verifier = format!("{u1}{u2}");
    let digest = sha256_bytes(verifier.as_bytes());
    let challenge = base64url_no_pad(&digest);
    (verifier, challenge)
}

pub fn build_pkce_authorize_url(client_id: &str, code_challenge: &str) -> String {
    let encoded_redirect = percent_encoding::utf8_percent_encode(
        TRAKT_PKCE_REDIRECT_URI,
        percent_encoding::NON_ALPHANUMERIC,
    );
    format!(
        "{TRAKT_AUTH_BASE}/oauth/authorize?response_type=code&client_id={}&redirect_uri={}&code_challenge={}&code_challenge_method=S256",
        client_id.trim(),
        encoded_redirect,
        code_challenge
    )
}

pub async fn exchange_pkce_code(
    client: &Client,
    client_id: &str,
    code: &str,
    code_verifier: &str,
) -> Result<TokenResponse> {
    let url = format!("{TRAKT_AUTH_BASE}/oauth/token");
    let resp = apply_trakt_headers(client.post(&url), client_id, None)
        .json(&json!({
            "code": code.trim(),
            "client_id": client_id.trim(),
            "redirect_uri": TRAKT_PKCE_REDIRECT_URI,
            "grant_type": "authorization_code",
            "code_verifier": code_verifier,
        }))
        .send()
        .await
        .context("Failed to exchange Trakt PKCE code")?;

    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        return Err(anyhow!("Trakt PKCE token exchange failed (HTTP {status}): {body}"));
    }

    resp.json::<TokenResponse>()
        .await
        .context("Failed to parse Trakt PKCE token response")
}

/// Pure-Rust FIPS 180-4 SHA-256 (zero external crate overhead)
fn sha256_bytes(data: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
        0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
        0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
        0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
        0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
        0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
        0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a,
        0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
    ];
    let bit_len = (data.len() as u64) * 8;
    let mut msg = data.to_vec();
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in msg.chunks_exact(64) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }

    let mut out = [0u8; 32];
    for (i, word) in h.iter().enumerate() {
        out[i * 4..(i + 1) * 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

fn base64url_no_pad(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity((bytes.len() * 4).div_ceil(3));
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((n >> 6) & 0x3f) as usize] as char);
        }
        if chunk.len() > 2 {
            out.push(TABLE[(n & 0x3f) as usize] as char);
        }
    }
    out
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
    let (url, body) = if client_secret.trim().is_empty() {
        (
            format!("{TRAKT_AUTH_BASE}/oauth/token"),
            json!({
                "refresh_token": refresh_token.trim(),
                "client_id": client_id.trim(),
                "redirect_uri": TRAKT_PKCE_REDIRECT_URI,
                "grant_type": "refresh_token",
            }),
        )
    } else {
        (
            format!("{TRAKT_API_BASE}/oauth/token"),
            json!({
                "refresh_token": refresh_token.trim(),
                "client_id": client_id.trim(),
                "client_secret": client_secret.trim(),
                "redirect_uri": "urn:ietf:wg:oauth:2.0:oob",
                "grant_type": "refresh_token",
            }),
        )
    };
    let resp = apply_trakt_headers(client.post(&url), client_id, None)
        .json(&body)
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

async fn force_refresh_token(client: &Client, storage: &Storage) -> Option<(String, String)> {
    let mut settings = storage.get_settings().unwrap_or_default();
    if settings.trakt_client_id.trim().is_empty() || settings.trakt_refresh_token.trim().is_empty() {
        return None;
    }
    let tok = refresh_access_token(
        client,
        &settings.trakt_client_id,
        &settings.trakt_client_secret,
        &settings.trakt_refresh_token,
    )
    .await
    .ok()?;
    let now = chrono::Utc::now().timestamp();
    let base = if tok.created_at > 0 { tok.created_at } else { now };
    settings.trakt_access_token = tok.access_token.clone();
    settings.trakt_refresh_token = tok.refresh_token;
    settings.trakt_token_expires_at = base + tok.expires_in;
    let _ = storage.save_settings(&settings);
    Some((settings.trakt_client_id, tok.access_token))
}

pub async fn send_scrobble(
    storage: &Storage,
    action: ScrobbleAction,
    target: &TraktMediaTarget,
    progress_pct: f64,
) -> Result<Option<String>> {
    let client = build_http_client()?;
    let Some((mut client_id, mut access_token)) =
        ensure_valid_credentials(&client, storage, true).await?
    else {
        return Ok(None);
    };
    let Some(payload) = build_scrobble_payload(target, progress_pct) else {
        return Ok(None);
    };

    let url = format!("{TRAKT_API_BASE}/{}", action.endpoint());
    let mut resp = apply_trakt_headers(client.post(&url), &client_id, Some(&access_token))
        .json(&payload)
        .send()
        .await
        .context("Trakt scrobble request failed")?;

    // Auto-refresh token and retry once on 401 Unauthorized
    if resp.status().as_u16() == 401 {
        if let Some((cid, tok)) = force_refresh_token(&client, storage).await {
            client_id = cid;
            access_token = tok;
            resp = apply_trakt_headers(client.post(&url), &client_id, Some(&access_token))
                .json(&payload)
                .send()
                .await
                .context("Trakt scrobble retry failed")?;
        }
    }

    let status_u16 = resp.status().as_u16();
    let label = target.display_label();
    if resp.status().is_success() || status_u16 == 409 {
        let msg = match action {
            ScrobbleAction::Start => format!("Scrobbling: {label} ({:.0}%)", progress_pct),
            ScrobbleAction::Pause => format!("Paused on Trakt: {label} ({:.0}%)", progress_pct),
            ScrobbleAction::Stop if progress_pct >= 80.0 || status_u16 == 409 => {
                format!("✓ Scrobbled to Trakt: {label}")
            }
            ScrobbleAction::Stop => format!("Stopped on Trakt: {label} ({:.0}%)", progress_pct),
        };
        debug!("Trakt: {msg}");
        Ok(Some(msg))
    } else {
        let code = resp.status();
        let body = resp.text().await.unwrap_or_default();
        warn!("Trakt {:?} returned HTTP {code}: {body}", action);
        Ok(Some(format!("Trakt scrobble warning (HTTP {code})")))
    }
}

pub async fn sync_watched(
    storage: &Storage,
    target: &TraktMediaTarget,
    watched: bool,
) -> Result<Option<String>> {
    let client = build_http_client()?;
    let Some((mut client_id, mut access_token)) =
        ensure_valid_credentials(&client, storage, true).await?
    else {
        return Ok(None);
    };
    let Some(payload) = build_sync_history_payload(target) else {
        return Ok(None);
    };

    let endpoint = if watched {
        "sync/history"
    } else {
        "sync/history/remove"
    };
    let url = format!("{TRAKT_API_BASE}/{endpoint}");
    let mut resp = apply_trakt_headers(client.post(&url), &client_id, Some(&access_token))
        .json(&payload)
        .send()
        .await
        .context("Trakt sync/history request failed")?;

    if resp.status().as_u16() == 401 {
        if let Some((cid, tok)) = force_refresh_token(&client, storage).await {
            client_id = cid;
            access_token = tok;
            resp = apply_trakt_headers(client.post(&url), &client_id, Some(&access_token))
                .json(&payload)
                .send()
                .await
                .context("Trakt sync/history retry failed")?;
        }
    }

    let label = target.display_label();
    if !resp.status().is_success() {
        let code = resp.status();
        let body = resp.text().await.unwrap_or_default();
        warn!("Trakt {endpoint} returned HTTP {code}: {body}");
        return Ok(Some(format!("Trakt sync warning (HTTP {code})")));
    }

    let body_text = resp.text().await.unwrap_or_default();
    if let Ok(v) = serde_json::from_str::<Value>(&body_text) {
        let nf = &v["not_found"];
        let missing_movies = nf["movies"].as_array().map(|a| !a.is_empty()).unwrap_or(false);
        let missing_shows = nf["shows"].as_array().map(|a| !a.is_empty()).unwrap_or(false);
        let missing_eps = nf["episodes"].as_array().map(|a| !a.is_empty()).unwrap_or(false);
        if missing_movies || missing_shows || missing_eps {
            warn!("Trakt {endpoint} did not match '{label}': {body_text}");
            return Ok(Some(format!("Trakt could not match: {label}")));
        }
    }

    let msg = if watched {
        format!("✓ Marked watched on Trakt: {label}")
    } else {
        format!("✓ Removed watched on Trakt: {label}")
    };
    debug!("Trakt: {msg}");
    Ok(Some(msg))
}

pub fn build_sync_rating_payload(target: &TraktMediaTarget, rating: u8) -> Option<Value> {
    let clamped = rating.clamp(1, 10);
    match target {
        TraktMediaTarget::Movie {
            tmdb_id,
            imdb_id,
            title,
            year,
        } => {
            let mut obj = build_media_object(*tmdb_id, imdb_id.as_deref(), title, *year);
            if rating > 0 {
                if let Some(m) = obj.as_object_mut() {
                    m.insert("rating".to_string(), json!(clamped));
                }
            }
            Some(json!({ "movies": [obj] }))
        }
        TraktMediaTarget::ShowAll {
            show_tmdb_id,
            show_imdb_id,
            show_title,
            show_year,
        }
        | TraktMediaTarget::Episode {
            show_tmdb_id,
            show_imdb_id,
            show_title,
            show_year,
            ..
        }
        | TraktMediaTarget::ShowEpisodeRange {
            show_tmdb_id,
            show_imdb_id,
            show_title,
            show_year,
            ..
        } => {
            let mut obj =
                build_media_object(*show_tmdb_id, show_imdb_id.as_deref(), show_title, *show_year);
            if rating > 0 {
                if let Some(m) = obj.as_object_mut() {
                    m.insert("rating".to_string(), json!(clamped));
                }
            }
            Some(json!({ "shows": [obj] }))
        }
    }
}

pub async fn sync_rating(
    storage: &Storage,
    target: &TraktMediaTarget,
    rating: u8,
) -> Result<Option<String>> {
    let client = build_http_client()?;
    let Some((mut client_id, mut access_token)) =
        ensure_valid_credentials(&client, storage, true).await?
    else {
        return Ok(None);
    };
    let Some(payload) = build_sync_rating_payload(target, rating) else {
        return Ok(None);
    };

    let endpoint = if rating > 0 {
        "sync/ratings"
    } else {
        "sync/ratings/remove"
    };
    let url = format!("{TRAKT_API_BASE}/{endpoint}");
    let mut resp = apply_trakt_headers(client.post(&url), &client_id, Some(&access_token))
        .json(&payload)
        .send()
        .await
        .context("Trakt sync/ratings request failed")?;

    if resp.status().as_u16() == 401 {
        if let Some((cid, tok)) = force_refresh_token(&client, storage).await {
            client_id = cid;
            access_token = tok;
            resp = apply_trakt_headers(client.post(&url), &client_id, Some(&access_token))
                .json(&payload)
                .send()
                .await
                .context("Trakt sync/ratings retry failed")?;
        }
    }

    let label = target.display_label();
    if !resp.status().is_success() {
        let code = resp.status();
        let body = resp.text().await.unwrap_or_default();
        warn!("Trakt {endpoint} returned HTTP {code}: {body}");
        return Ok(Some(format!("Trakt rating warning (HTTP {code})")));
    }

    let msg = if rating > 0 {
        format!("✓ Rated {rating}/10 on Trakt: {label}")
    } else {
        format!("✓ Cleared Trakt rating: {label}")
    };
    debug!("Trakt: {msg}");
    Ok(Some(msg))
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
    #[serde(default)]
    title: String,
    #[serde(default)]
    year: Option<u32>,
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
    aired: Option<u32>,
    #[serde(default)]
    completed: Option<u32>,
    #[serde(default)]
    episodes: Vec<WatchedEpisodeEntry>,
}

#[derive(Debug, Deserialize)]
struct WatchedEpisodeEntry {
    number: u32,
    #[serde(default)]
    completed: Option<bool>,
    #[serde(default)]
    plays: Option<u32>,
}

fn ingest_watched_shows(shows: Vec<WatchedShowEntry>, out: &mut TraktWatchedPull) {
    for entry in shows {
        let tmdb_opt = entry.show.ids.tmdb;
        let imdb_opt = entry.show.ids.imdb.filter(|s| !s.is_empty());
        let mut show_seasons: Vec<(u32, Vec<u32>)> = Vec::new();
        let mut total_aired: u32 = 0;
        let mut total_completed: u32 = 0;
        let mut saw_progress_counts = false;

        for s in entry.seasons {
            if s.number > 0 {
                if let (Some(aired), Some(comp)) = (s.aired, s.completed) {
                    saw_progress_counts = true;
                    total_aired = total_aired.saturating_add(aired);
                    total_completed = total_completed.saturating_add(comp);
                }
            }
            let mut ep_nums = Vec::with_capacity(s.episodes.len());
            for ep in s.episodes {
                let is_watched = match (ep.completed, ep.plays) {
                    (Some(c), _) => c,
                    (None, Some(p)) => p > 0,
                    (None, None) => true,
                };
                if !is_watched {
                    continue;
                }
                ep_nums.push(ep.number);
                if let Some(tmdb) = tmdb_opt {
                    out.episode_tmdb_keys.insert((tmdb, s.number, ep.number));
                }
                if let Some(ref imdb) = imdb_opt {
                    out.episode_imdb_keys
                        .insert((imdb.clone(), s.number, ep.number));
                }
            }
            if !ep_nums.is_empty() {
                show_seasons.push((s.number, ep_nums));
            }
        }

        if let Some(tmdb) = tmdb_opt {
            if saw_progress_counts && total_aired > 0 && total_completed >= total_aired {
                out.show_watched_tmdb_ids.insert(tmdb);
            }
        }

        out.shows.push(TraktWatchedShowItem {
            tmdb_id: tmdb_opt,
            imdb_id: imdb_opt,
            title: entry.show.title,
            year: entry.show.year,
            seasons: show_seasons,
        });
    }
}

fn pagination_page_count(resp: &reqwest::Response) -> u32 {
    resp.headers()
        .get("x-pagination-page-count")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u32>().ok())
        .unwrap_or(1)
        .clamp(1, 50)
}

pub async fn pull_watched_history(storage: &Storage) -> Result<TraktWatchedPull> {
    let client = build_http_client()?;
    let Some((mut client_id, mut access_token)) =
        ensure_valid_credentials(&client, storage, false).await?
    else {
        return Err(anyhow!("Trakt is not connected"));
    };

    let mut out = TraktWatchedPull::default();

    // 1. Watched movies (paginated)
    let mut page = 1u32;
    loop {
        let movies_url = format!("{TRAKT_API_BASE}/sync/watched/movies?page={page}&limit=100");
        let mut m_resp =
            apply_trakt_headers(client.get(&movies_url), &client_id, Some(&access_token))
                .send()
                .await
                .context("Failed to fetch Trakt watched movies")?;
        if page == 1 && m_resp.status().as_u16() == 401 {
            if let Some((cid, tok)) = force_refresh_token(&client, storage).await {
                client_id = cid;
                access_token = tok;
                m_resp =
                    apply_trakt_headers(client.get(&movies_url), &client_id, Some(&access_token))
                        .send()
                        .await
                        .context("Failed to fetch Trakt watched movies on retry")?;
            }
        }
        if !m_resp.status().is_success() {
            return Err(anyhow!(
                "Trakt watched movies failed with HTTP {}",
                m_resp.status()
            ));
        }
        let total_pages = pagination_page_count(&m_resp);
        let movies: Vec<WatchedMovieEntry> = match m_resp.json().await {
            Ok(v) => v,
            Err(e) => {
                warn!("Failed to parse Trakt watched movies page {page}: {e}");
                break;
            }
        };
        let count = movies.len();
        for entry in movies {
            let tmdb_opt = entry.movie.ids.tmdb;
            let imdb_opt = entry.movie.ids.imdb.filter(|s| !s.is_empty());
            if let Some(tmdb) = tmdb_opt {
                out.movie_tmdb_ids.insert(tmdb);
            }
            if let Some(ref imdb) = imdb_opt {
                out.movie_imdb_ids.insert(imdb.clone());
            }
            out.movies.push(TraktWatchedMovieItem {
                tmdb_id: tmdb_opt,
                imdb_id: imdb_opt,
                title: entry.movie.title,
                year: entry.movie.year,
            });
        }
        if page >= total_pages || count == 0 {
            break;
        }
        page += 1;
    }

    // 2. Watched shows & episodes (Trakt requires extended=progress to include seasons/episodes)
    let mut page = 1u32;
    loop {
        let shows_url = format!(
            "{TRAKT_API_BASE}/sync/watched/shows?extended=progress&page={page}&limit=100"
        );
        let mut s_resp =
            apply_trakt_headers(client.get(&shows_url), &client_id, Some(&access_token))
                .send()
                .await
                .context("Failed to fetch Trakt watched shows")?;
        if page == 1 && s_resp.status().as_u16() == 401 {
            if let Some((cid, tok)) = force_refresh_token(&client, storage).await {
                client_id = cid;
                access_token = tok;
                s_resp =
                    apply_trakt_headers(client.get(&shows_url), &client_id, Some(&access_token))
                        .send()
                        .await
                        .context("Failed to fetch Trakt watched shows on retry")?;
            }
        }
        if !s_resp.status().is_success() {
            return Err(anyhow!(
                "Trakt watched shows failed with HTTP {}",
                s_resp.status()
            ));
        }
        let total_pages = pagination_page_count(&s_resp);
        let shows: Vec<WatchedShowEntry> = match s_resp.json().await {
            Ok(v) => v,
            Err(e) => {
                warn!("Failed to parse Trakt watched shows page {page}: {e}");
                break;
            }
        };
        let count = shows.len();
        ingest_watched_shows(shows, &mut out);
        if page >= total_pages || count == 0 {
            break;
        }
        page += 1;
    }

    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_pkce_sha256_rfc7636_vector() {
        // RFC 7636 Appendix B test vector
        let verifier = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
        let challenge = base64url_no_pad(&sha256_bytes(verifier.as_bytes()));
        assert_eq!(challenge, "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM");
    }

    #[test]
    fn test_parse_watched_shows_extended_progress() {
        let raw = r#"[
            {
                "plays": 2,
                "show": {
                    "title": "Breaking Bad",
                    "year": 2008,
                    "ids": { "tmdb": 1396, "imdb": "tt0903747" }
                },
                "seasons": [
                    {
                        "number": 1,
                        "aired": 2,
                        "completed": 2,
                        "episodes": [
                            { "number": 1, "completed": true },
                            { "number": 2, "completed": true }
                        ]
                    }
                ]
            },
            {
                "plays": 1,
                "show": {
                    "title": "Attack on Titan",
                    "year": 2013,
                    "ids": { "tmdb": 1429, "imdb": "tt2560140" }
                },
                "seasons": [
                    {
                        "number": 1,
                        "aired": 2,
                        "completed": 1,
                        "episodes": [
                            { "number": 1, "completed": true },
                            { "number": 2, "completed": false }
                        ]
                    }
                ]
            }
        ]"#;
        let entries: Vec<WatchedShowEntry> = serde_json::from_str(raw).unwrap();
        let mut pull = TraktWatchedPull::default();
        ingest_watched_shows(entries, &mut pull);

        assert_eq!(pull.shows.len(), 2);
        assert!(pull.show_watched_tmdb_ids.contains(&1396));
        assert!(!pull.show_watched_tmdb_ids.contains(&1429));
        assert!(pull.episode_tmdb_keys.contains(&(1396, 1, 1)));
        assert!(pull.episode_tmdb_keys.contains(&(1396, 1, 2)));
        assert!(pull.episode_tmdb_keys.contains(&(1429, 1, 1)));
        assert!(!pull.episode_tmdb_keys.contains(&(1429, 1, 2)));
    }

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

    #[test]
    fn test_sync_rating_payload() {
        let target = TraktMediaTarget::Movie {
            tmdb_id: Some(693134),
            imdb_id: Some("tt15239678".to_string()),
            title: "Dune: Part Two".to_string(),
            year: Some(2024),
        };
        let payload = build_sync_rating_payload(&target, 9).unwrap();
        assert_eq!(payload["movies"][0]["rating"], 9);
        assert_eq!(payload["movies"][0]["ids"]["tmdb"], 693134);
    }
}

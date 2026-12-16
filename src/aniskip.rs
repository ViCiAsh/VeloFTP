use crate::builtin_player::ChapterMarker;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SkipKind {
    Op,
    Ed,
}

impl SkipKind {
    pub fn button_label(self) -> &'static str {
        match self {
            SkipKind::Op => "Skip Intro",
            SkipKind::Ed => "Skip Outro",
        }
    }

    pub fn tag(self) -> &'static str {
        match self {
            SkipKind::Op => "op",
            SkipKind::Ed => "ed",
        }
    }
}

#[derive(Clone, Debug)]
pub struct SkipSegment {
    pub kind: SkipKind,
    pub start_secs: f64,
    pub end_secs: f64,
}

#[derive(Clone, Debug, Default)]
enum FetchStatus {
    #[default]
    Idle,
    Loading,
    Ready(Vec<SkipSegment>),
    NotFound,
}

#[derive(Default)]
struct AniSkipStore {
    active_key: String,
    status: FetchStatus,
    /// Cache normalized title(+season) -> Option<mal_id> across episodes
    mal_id_cache: HashMap<String, Option<u64>>,
    /// Guard so auto-skip only triggers once per (episode_key, skip_kind)
    auto_skipped: HashSet<(String, &'static str)>,
}

static STORE: OnceLock<Mutex<AniSkipStore>> = OnceLock::new();

fn store() -> &'static Mutex<AniSkipStore> {
    STORE.get_or_init(|| Mutex::new(AniSkipStore::default()))
}

#[derive(Debug, Clone)]
pub struct ParsedAnimeEpisode {
    pub title: String,
    pub season: Option<u32>,
    pub episode: u32,
}

/// Extracts a clean anime title, optional season number, and episode number
/// from player title & subtitle strings (e.g. `"Beyond Time's Gaze · S1E53"`).
pub fn parse_anime_episode(title: &str, subtitle: &str) -> Option<ParsedAnimeEpisode> {
    let combined = format!("{title} {subtitle}");

    // Prefer explicit S#E# first so we also know the season number
    let se_re = regex::Regex::new(r"(?i)\bS(\d{1,2})\s*E(\d{1,4})\b").ok()?;
    let (season, episode) = if let Some(caps) = se_re.captures(&combined) {
        let s = caps.get(1)?.as_str().parse::<u32>().ok()?;
        let e = caps.get(2)?.as_str().parse::<u32>().ok()?;
        (Some(s), e)
    } else {
        let ep_re = regex::Regex::new(r"(?i)(?:\bEp(?:isode)?\.?\s*(\d{1,4})\b|\bE(\d{1,4})\b)").ok()?;
        let caps = ep_re.captures(&combined)?;
        let ep_str = caps.get(1).or_else(|| caps.get(2))?.as_str();
        (None, ep_str.parse::<u32>().ok()?)
    };

    if episode == 0 {
        return None;
    }

    // Strip episode suffix, resolution tags, brackets, and release year from title
    let mut clean = title
        .split('·')
        .next()
        .unwrap_or(title)
        .split(" - ")
        .next()
        .unwrap_or(title)
        .trim()
        .to_string();

    if let Ok(strip_re) = regex::Regex::new(
        r"(?i)\s*(?:\[[^\]]*\]|\((?:19|20)\d{2}\)|\bS\d{1,2}\s*E\d{1,4}\b|\bEp(?:isode)?\.?\s*\d+).*$",
    ) {
        clean = strip_re.replace(&clean, "").trim().to_string();
    }

    if clean.len() < 2 {
        return None;
    }

    Some(ParsedAnimeEpisode {
        title: clean,
        season,
        episode,
    })
}

/// Ensures AniSkip lookup has been triggered once for `seg_key`.
pub fn ensure_fetched_async(
    seg_key: &str,
    title: &str,
    subtitle: &str,
    rt: &Arc<tokio::runtime::Runtime>,
) {
    {
        let mut guard = store().lock().unwrap_or_else(|e| e.into_inner());
        if guard.active_key == seg_key && !matches!(guard.status, FetchStatus::Idle) {
            return;
        }
        guard.active_key = seg_key.to_string();
        guard.status = FetchStatus::Loading;
    }

    let Some(parsed) = parse_anime_episode(title, subtitle) else {
        let mut guard = store().lock().unwrap_or_else(|e| e.into_inner());
        if guard.active_key == seg_key {
            guard.status = FetchStatus::NotFound;
        }
        return;
    };

    let key_owned = seg_key.to_string();
    rt.spawn(async move {
        let result = fetch_skip_segments(&parsed).await;
        let mut guard = store().lock().unwrap_or_else(|e| e.into_inner());
        if guard.active_key == key_owned {
            guard.status = match result {
                Some(segs) if !segs.is_empty() => FetchStatus::Ready(segs),
                _ => FetchStatus::NotFound,
            };
        }
    });
}

/// Clears active state (e.g. when playback stops or user disables/re-enables AniSkip).
pub fn clear_active() {
    let mut guard = store().lock().unwrap_or_else(|e| e.into_inner());
    guard.active_key.clear();
    guard.status = FetchStatus::Idle;
}

/// Classifies embedded MKV/MP4 chapters into OP (Intro) and ED (Outro) skip segments.
/// Supports English/Japanese/Chinese chapter names (OP, Opening, Intro, ED, Ending, Credits,
/// 片头, 片尾, etc.) and falls back to duration/position heuristics for unnamed chapters.
pub fn extract_chapter_segments(
    chapters: &[ChapterMarker],
    duration_secs: f64,
) -> Vec<SkipSegment> {
    if chapters.is_empty() || duration_secs <= 60.0 {
        return Vec::new();
    }

    let mut out: Vec<SkipSegment> = Vec::new();
    let mut has_op = false;
    let mut has_ed = false;

    for (i, ch) in chapters.iter().enumerate() {
        let start = ch.start_secs.max(0.0);
        let end = ch
            .end_secs
            .or_else(|| chapters.get(i + 1).map(|n| n.start_secs))
            .unwrap_or(duration_secs)
            .min(duration_secs);
        let len = end - start;
        if len < 5.0 {
            continue;
        }

        let t = ch.title.trim().to_lowercase();
        let is_named_op = t == "op"
            || t.starts_with("op ")
            || t.starts_with("op:")
            || t.contains("opening")
            || t.contains("intro")
            || t.contains("title sequence")
            || t.contains("recap")
            || t.contains("片头")
            || t.contains("主题曲");
        let is_named_ed = t == "ed"
            || t.starts_with("ed ")
            || t.starts_with("ed:")
            || t.contains("ending")
            || t.contains("outro")
            || t.contains("credits")
            || t.contains("preview")
            || t.contains("next episode")
            || t.contains("片尾")
            || t.contains("预告");

        if is_named_op {
            has_op = true;
            out.push(SkipSegment {
                kind: SkipKind::Op,
                start_secs: start,
                end_secs: end,
            });
            continue;
        }
        if is_named_ed {
            has_ed = true;
            out.push(SkipSegment {
                kind: SkipKind::Ed,
                start_secs: start,
                end_secs: end,
            });
            continue;
        }

        // Heuristic fallback for generic/unnamed chapter markers (e.g. "Chapter 1")
        let is_generic = t.is_empty()
            || t.starts_with("chapter ")
            || t.chars().all(|c| c.is_ascii_digit() || c == '.' || c == ':');
        if is_generic {
            if !has_op && start <= 180.0 && (40.0..=180.0).contains(&len) {
                has_op = true;
                out.push(SkipSegment {
                    kind: SkipKind::Op,
                    start_secs: start,
                    end_secs: end,
                });
            } else if !has_ed
                && duration_secs > 300.0
                && start >= duration_secs * 0.72
                && (40.0..=220.0).contains(&len)
            {
                has_ed = true;
                out.push(SkipSegment {
                    kind: SkipKind::Ed,
                    start_secs: start,
                    end_secs: end,
                });
            }
        }
    }

    out
}

/// Returns the best active OP/ED segment from embedded chapters (if enabled) or AniSkip (if enabled).
pub fn active_segment_combined(
    seg_key: &str,
    pos_secs: f64,
    chapters: &[ChapterMarker],
    duration_secs: f64,
    chapters_enabled: bool,
    aniskip_enabled: bool,
) -> Option<SkipSegment> {
    if chapters_enabled {
        let ch_segs = extract_chapter_segments(chapters, duration_secs);
        if let Some(seg) = ch_segs
            .into_iter()
            .find(|s| pos_secs >= s.start_secs && pos_secs < (s.end_secs - 0.5))
        {
            return Some(seg);
        }
    }
    if aniskip_enabled {
        return active_segment(seg_key, pos_secs);
    }
    None
}

/// Returns normalized seek-bar highlight ratios `(op_start, op_end, ed_start, ed_end)`
/// from embedded chapters (preferred when enabled & present) or AniSkip.
pub fn seek_bar_ratios_combined(
    seg_key: &str,
    chapters: &[ChapterMarker],
    duration_secs: f64,
    chapters_enabled: bool,
    aniskip_enabled: bool,
) -> (f32, f32, f32, f32) {
    if duration_secs <= 1.0 {
        return (0.0, 0.0, 0.0, 0.0);
    }
    if chapters_enabled {
        let ch_segs = extract_chapter_segments(chapters, duration_secs);
        if !ch_segs.is_empty() {
            return ratios_from_segments(&ch_segs, duration_secs);
        }
    }
    if aniskip_enabled {
        return seek_bar_ratios(seg_key, duration_secs);
    }
    (0.0, 0.0, 0.0, 0.0)
}

fn ratios_from_segments(segs: &[SkipSegment], duration_secs: f64) -> (f32, f32, f32, f32) {
    let mut op = (0.0f32, 0.0f32);
    let mut ed = (0.0f32, 0.0f32);
    for s in segs {
        let a = (s.start_secs / duration_secs).clamp(0.0, 1.0) as f32;
        let b = (s.end_secs / duration_secs).clamp(0.0, 1.0) as f32;
        if b > a {
            match s.kind {
                SkipKind::Op => op = (a, b),
                SkipKind::Ed => ed = (a, b),
            }
        }
    }
    (op.0, op.1, ed.0, ed.1)
}

/// Combined human-readable status string for the Player Settings drawer.
pub fn status_text_combined(
    seg_key: &str,
    chapters: &[ChapterMarker],
    duration_secs: f64,
    chapters_enabled: bool,
    aniskip_enabled: bool,
) -> &'static str {
    if !chapters_enabled && !aniskip_enabled {
        return "Off";
    }
    if chapters_enabled {
        let ch_segs = extract_chapter_segments(chapters, duration_secs);
        if !ch_segs.is_empty() {
            let has_op = ch_segs.iter().any(|s| s.kind == SkipKind::Op);
            let has_ed = ch_segs.iter().any(|s| s.kind == SkipKind::Ed);
            return match (has_op, has_ed) {
                (true, true) => "Video Chapters: OP + ED",
                (true, false) => "Video Chapters: OP",
                (false, true) => "Video Chapters: ED",
                (false, false) => "No chapters found",
            };
        }
    }
    if aniskip_enabled {
        return status_text(seg_key, true);
    }
    "No OP/ED chapters in file"
}

/// Returns the active OP/ED segment covering `pos_secs`, if any.
pub fn active_segment(seg_key: &str, pos_secs: f64) -> Option<SkipSegment> {
    let guard = store().lock().unwrap_or_else(|e| e.into_inner());
    if guard.active_key != seg_key {
        return None;
    }
    let FetchStatus::Ready(ref segs) = guard.status else {
        return None;
    };
    segs.iter()
        .find(|s| pos_secs >= s.start_secs && pos_secs < (s.end_secs - 0.5))
        .cloned()
}

/// Returns `true` the first time auto-skip should fire for `(seg_key, kind)`,
/// then records it so manual rewinds back into the OP/ED won't re-trigger auto-skip.
pub fn claim_auto_skip(seg_key: &str, kind: SkipKind) -> bool {
    let mut guard = store().lock().unwrap_or_else(|e| e.into_inner());
    guard.auto_skipped.insert((seg_key.to_string(), kind.tag()))
}

/// Returns normalized seek-bar highlight ratios `(op_start, op_end, ed_start, ed_end)` in `0.0..=1.0`.
pub fn seek_bar_ratios(seg_key: &str, duration_secs: f64) -> (f32, f32, f32, f32) {
    if duration_secs <= 1.0 {
        return (0.0, 0.0, 0.0, 0.0);
    }
    let guard = store().lock().unwrap_or_else(|e| e.into_inner());
    if guard.active_key != seg_key {
        return (0.0, 0.0, 0.0, 0.0);
    }
    let FetchStatus::Ready(ref segs) = guard.status else {
        return (0.0, 0.0, 0.0, 0.0);
    };
    let mut op = (0.0f32, 0.0f32);
    let mut ed = (0.0f32, 0.0f32);
    for s in segs {
        let a = (s.start_secs / duration_secs).clamp(0.0, 1.0) as f32;
        let b = (s.end_secs / duration_secs).clamp(0.0, 1.0) as f32;
        if b > a {
            match s.kind {
                SkipKind::Op => op = (a, b),
                SkipKind::Ed => ed = (a, b),
            }
        }
    }
    (op.0, op.1, ed.0, ed.1)
}

/// Human-readable status string for the Player Settings drawer.
pub fn status_text(seg_key: &str, enabled: bool) -> &'static str {
    if !enabled {
        return "Off";
    }
    let guard = store().lock().unwrap_or_else(|e| e.into_inner());
    if guard.active_key != seg_key {
        return "Idle";
    }
    match guard.status {
        FetchStatus::Idle => "Idle",
        FetchStatus::Loading => "Checking AniSkip...",
        FetchStatus::NotFound => "No timestamps found",
        FetchStatus::Ready(ref segs) => {
            let has_op = segs.iter().any(|s| s.kind == SkipKind::Op);
            let has_ed = segs.iter().any(|s| s.kind == SkipKind::Ed);
            match (has_op, has_ed) {
                (true, true) => "OP + ED detected",
                (true, false) => "OP detected",
                (false, true) => "ED detected",
                (false, false) => "No timestamps found",
            }
        }
    }
}

async fn fetch_skip_segments(parsed: &ParsedAnimeEpisode) -> Option<Vec<SkipSegment>> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(6))
        .user_agent("VeloFTP/1.1")
        .build()
        .ok()?;

    // Build season-aware Jikan query candidates (Season 2+ often has its own MAL entry)
    let mut candidates = Vec::with_capacity(2);
    if let Some(s) = parsed.season.filter(|&s| s > 1) {
        candidates.push(format!("{} Season {}", parsed.title, s));
    }
    candidates.push(parsed.title.clone());

    for query in candidates {
        let Some(mal_id) = resolve_mal_id(&client, &query).await else {
            continue;
        };
        if let Some(segs) = query_aniskip(&client, mal_id, parsed.episode).await {
            if !segs.is_empty() {
                return Some(segs);
            }
        }
    }
    None
}

async fn resolve_mal_id(client: &reqwest::Client, query: &str) -> Option<u64> {
    let cache_key = query.to_lowercase();
    {
        let guard = store().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(cached) = guard.mal_id_cache.get(&cache_key) {
            return *cached;
        }
    }

    let encoded =
        percent_encoding::utf8_percent_encode(query, percent_encoding::NON_ALPHANUMERIC).to_string();
    let url = format!("https://api.jikan.moe/v4/anime?q={encoded}&limit=1");
    let mal_id = match client.get(&url).send().await {
        Ok(resp) if resp.status().is_success() => resp
            .json::<serde_json::Value>()
            .await
            .ok()
            .and_then(|val| {
                val.get("data")?
                    .as_array()?
                    .first()?
                    .get("mal_id")?
                    .as_u64()
            }),
        _ => None,
    };

    let mut guard = store().lock().unwrap_or_else(|e| e.into_inner());
    guard.mal_id_cache.insert(cache_key, mal_id);
    mal_id
}

async fn query_aniskip(
    client: &reqwest::Client,
    mal_id: u64,
    episode: u32,
) -> Option<Vec<SkipSegment>> {
    let url = format!(
        "https://api.aniskip.com/v2/skip-times/{mal_id}/{episode}?types=op&types=ed&episodeLength=0"
    );
    let resp = client.get(&url).send().await.ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let val = resp.json::<serde_json::Value>().await.ok()?;
    let results = val.get("results")?.as_array()?;

    let mut segs = Vec::new();
    for item in results {
        let kind = match item.get("skipType").and_then(|t| t.as_str()) {
            Some("op") => SkipKind::Op,
            Some("ed") => SkipKind::Ed,
            _ => continue,
        };
        if let Some(iv) = item.get("interval") {
            let start = iv.get("startTime").and_then(|v| v.as_f64()).unwrap_or(0.0);
            let end = iv.get("endTime").and_then(|v| v.as_f64()).unwrap_or(0.0);
            if end > start + 5.0 {
                segs.push(SkipSegment {
                    kind,
                    start_secs: start,
                    end_secs: end,
                });
            }
        }
    }
    Some(segs)
}

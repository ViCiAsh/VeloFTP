use crate::models::MediaKind;
use regex::Regex;
use std::sync::OnceLock;

const VIDEO_EXTENSIONS: &[&str] = &[
    "mp4", "mkv", "avi", "mov", "wmv", "flv", "webm", "m4v", "ts", "mpg", "mpeg",
];

pub fn is_video_file(name: &str) -> bool {
    extension_of(name)
        .map(|ext| VIDEO_EXTENSIONS.contains(&ext.as_str()))
        .unwrap_or(false)
}

pub fn extension_of(name: &str) -> Option<String> {
    let dot = name.rfind('.')?;
    if dot + 1 >= name.len() {
        return None;
    }
    Some(name[dot + 1..].to_ascii_lowercase())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedMedia {
    pub kind: MediaKind,
    pub title: String,
    pub year: Option<u16>,
    pub season: Option<u16>,
    pub episode: Option<u16>,
    pub quality: Option<String>,
    pub tmdb_key: String,
}

fn sxxexx_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)(?:^|[.\s_\-\[])s(\d{1,2})[\s._-]*e(\d{1,3})(?:[.\s_\-\]]|$)").unwrap()
    })
}

fn nxnn_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)(?:^|[.\s_\-])(\d{1,2})x(\d{1,3})(?:[.\s_\-]|$)").unwrap())
}

fn season_folder_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)season[\s._-]*(\d{1,2})").unwrap())
}

fn ep_only_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)(?:^|[.\s_\-])e(?:p|pisode)?[\s._-]*(\d{1,3})(?:[.\s_\-]|$)").unwrap())
}

fn year_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?:^|[.\s_\-\(\[])((?:19|20)\d{2})(?:[.\s_\-\)\]]|$)").unwrap())
}

fn quality_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)\b(2160p|4k|1080p|720p|480p|bluray|bdrip|web-dl|webrip|hdrip|remux)\b")
            .unwrap()
    })
}

fn junk_tail_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)\b(2160p|4k|1080p|720p|480p|bluray|bdrip|web-dl|webrip|hdrip|hdtv|remux|x264|x265|h264|h265|hevc|av1|aac|ac3|dts|ddp5|yify|rarbg|amzn|nf|proper|repack|extended|unrated|dual[\s._-]?audio|hindi|english)\b.*$").unwrap()
    })
}

/// Parses a video filename and its parent folder path into structured media metadata.
pub fn parse_media_filename(file_name: &str, parent_folders: &[String]) -> ParsedMedia {
    let stem = match file_name.rfind('.') {
        Some(idx) => &file_name[..idx],
        None => file_name,
    };

    let quality = quality_re()
        .find(stem)
        .map(|m| m.as_str().to_string());

    // 1. Check for SxxExx or NxNN in filename
    let mut season: Option<u16> = None;
    let mut episode: Option<u16> = None;
    let mut split_at: Option<usize> = None;

    if let Some(caps) = sxxexx_re().captures(stem) {
        season = caps.get(1).and_then(|m| m.as_str().parse().ok());
        episode = caps.get(2).and_then(|m| m.as_str().parse().ok());
        split_at = caps.get(0).map(|m| m.start());
    } else if let Some(caps) = nxnn_re().captures(stem) {
        season = caps.get(1).and_then(|m| m.as_str().parse().ok());
        episode = caps.get(2).and_then(|m| m.as_str().parse().ok());
        split_at = caps.get(0).map(|m| m.start());
    } else if let Some(s_folder) = parent_folders
        .iter()
        .rev()
        .find_map(|f| season_folder_re().captures(f).and_then(|c| c.get(1)))
    {
        season = s_folder.as_str().parse().ok();
        if let Some(ecaps) = ep_only_re().captures(stem) {
            episode = ecaps.get(1).and_then(|m| m.as_str().parse().ok());
            split_at = ecaps.get(0).map(|m| m.start());
        }
    }

    let is_episode = season.is_some() && episode.is_some();

    // Determine raw title candidate
    let mut candidate = if let Some(idx) = split_at {
        stem[..idx].to_string()
    } else {
        stem.to_string()
    };

    // If episode title ended up empty (e.g. file is just "S01E01.mkv" inside "Show Name/Season 1/"),
    // fall back to parent folder name.
    if is_episode && clean_title(&candidate).is_empty() {
        for folder in parent_folders.iter().rev() {
            if !season_folder_re().is_match(folder) && !folder.is_empty() {
                candidate = folder.clone();
                break;
            }
        }
    }

    // Extract year
    let mut year: Option<u16> = None;
    if let Some(ycaps) = year_re().captures(&candidate) {
        if let Some(ym) = ycaps.get(1) {
            year = ym.as_str().parse().ok();
            if let Some(full) = ycaps.get(0) {
                candidate = candidate[..full.start()].to_string();
            }
        }
    } else if let Some(ycaps) = year_re().captures(stem) {
        year = ycaps.get(1).and_then(|m| m.as_str().parse().ok());
    }

    candidate = junk_tail_re().replace(&candidate, "").to_string();
    let title = clean_title(&candidate);
    let final_title = if title.is_empty() {
        clean_title(stem)
    } else {
        title
    };

    let kind = if is_episode {
        MediaKind::Episode
    } else {
        MediaKind::Movie
    };

    let tmdb_key = match kind {
        MediaKind::Episode => format!("tv:{}", final_title.to_lowercase()),
        _ => match year {
            Some(y) => format!("movie:{}:{}", final_title.to_lowercase(), y),
            None => format!("movie:{}", final_title.to_lowercase()),
        },
    };

    ParsedMedia {
        kind,
        title: final_title,
        year,
        season,
        episode,
        quality,
        tmdb_key,
    }
}

fn clean_title(raw: &str) -> String {
    let replaced: String = raw
        .chars()
        .map(|c| match c {
            '.' | '_' => ' ',
            _ => c,
        })
        .collect();
    replaced
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .trim_matches(|c: char| c == '-' || c == '[' || c == ']' || c == '(' || c == ')')
        .trim()
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_movie_with_year_and_quality() {
        let p = parse_media_filename("Inception.2010.1080p.BluRay.x264.YIFY.mkv", &[]);
        assert_eq!(p.kind, MediaKind::Movie);
        assert_eq!(p.title, "Inception");
        assert_eq!(p.year, Some(2010));
        assert_eq!(p.quality.as_deref(), Some("1080p"));
        assert_eq!(p.tmdb_key, "movie:inception:2010");
    }

    #[test]
    fn parses_tv_episode_sxxexx() {
        let p = parse_media_filename("Breaking.Bad.S02E05.720p.WEB-DL.mkv", &[]);
        assert_eq!(p.kind, MediaKind::Episode);
        assert_eq!(p.title, "Breaking Bad");
        assert_eq!(p.season, Some(2));
        assert_eq!(p.episode, Some(5));
        assert_eq!(p.quality.as_deref(), Some("720p"));
        assert_eq!(p.tmdb_key, "tv:breaking bad");
    }

    #[test]
    fn parses_episode_from_parent_season_folder() {
        let parents = vec!["Severance".to_string(), "Season 1".to_string()];
        let p = parse_media_filename("E01.1080p.mkv", &parents);
        assert_eq!(p.kind, MediaKind::Episode);
        assert_eq!(p.title, "Severance");
        assert_eq!(p.season, Some(1));
        assert_eq!(p.episode, Some(1));
    }
}

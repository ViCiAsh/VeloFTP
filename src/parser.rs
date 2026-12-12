use crate::models::{MediaCategory, MediaKind};
use regex::Regex;
use std::sync::OnceLock;

const VIDEO_EXTENSIONS: &[&str] = &[
    "mp4", "mkv", "avi", "mov", "wmv", "flv", "webm", "m4v", "ts", "m2ts", "mts", "mpg", "mpeg",
    "mpeg4", "vob", "ogm", "ogv", "3gp", "divx", "rmvb", "rm", "asf", "f4v", "mxf",
];

const SUBTITLE_EXTENSIONS: &[&str] = &["srt", "vtt", "ass", "ssa"];

pub fn is_video_file(name: &str) -> bool {
    extension_of(name)
        .map(|ext| VIDEO_EXTENSIONS.contains(&ext.as_str()))
        .unwrap_or(false)
}

pub fn is_subtitle_file(name: &str) -> bool {
    extension_of(name)
        .map(|ext| SUBTITLE_EXTENSIONS.contains(&ext.as_str()))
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
    pub category: MediaCategory,
    pub title: String,
    pub year: Option<u16>,
    pub season: Option<u16>,
    pub episode: Option<u16>,
    pub quality: Option<String>,
    pub tmdb_key: String,
}

fn sxxexx_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)(?:^|[.\s_\-\[\(])(?:s(\d{1,2})(?:[\s._-]*(?:part|pt|cour|p)[\s._-]*\d{1,2})?[\s._-]*e(?:p)?(\d{1,4})|season[\s._-]*(\d{1,2})(?:[\s._-]*(?:part|pt|cour)[\s._-]*\d{1,2})?[\s._-]+e(?:p|pisode)?[\s._-]*(\d{1,4}))").ok()
    })
    .as_ref()
}

/// Fallback episode-number extractor for unusual filenames inside a known show/season folder:
/// 1) Glued E/EP markers like "Part1E38", "RemakeE02", "Cour2EP14"
/// 2) Trailing episode numbers after stripping tags/quality like "Show Name 05 [1080p] [ABCD]"
fn extract_episode_fallback(clean_stem: &str) -> Option<u16> {
    static GLUED_E: OnceLock<Option<Regex>> = OnceLock::new();
    let glued = GLUED_E.get_or_init(|| {
        Regex::new(r"(?i)(?:part|pt|cour|remake|special|ova|sp|v|p|\d)[\s._-]*e(?:p)?(\d{1,4})(?:[.\s_\-\]\)]|$)").ok()
    });
    if let Some(caps) = glued.as_ref().and_then(|re| re.captures(clean_stem)) {
        if let Some(n) = caps.get(1).and_then(|m| m.as_str().parse::<u16>().ok()) {
            if n < 1900 {
                return Some(n);
            }
        }
    }

    // Strip [tags], (tags), and quality/codec tail, then look for a trailing standalone episode number
    let mut stripped = clean_stem.to_string();
    if let Some(re) = bracket_tag_re() {
        stripped = re.replace_all(&stripped, " ").to_string();
    }
    if let Some(re) = junk_tail_re() {
        stripped = re.replace(&stripped, " ").to_string();
    }
    static PAREN_ANY: OnceLock<Option<Regex>> = OnceLock::new();
    if let Some(re) = PAREN_ANY.get_or_init(|| Regex::new(r"\([^)]*\)").ok()) {
        stripped = re.replace_all(&stripped, " ").to_string();
    }
    static TRAILING_NUM: OnceLock<Option<Regex>> = OnceLock::new();
    if let Some(caps) = TRAILING_NUM
        .get_or_init(|| Regex::new(r"(?:^|[\s._\-–—#])(\d{1,4})(?:v\d)?\s*$").ok())
        .as_ref()
        .and_then(|re| re.captures(stripped.trim()))
    {
        if let Some(n) = caps.get(1).and_then(|m| m.as_str().parse::<u16>().ok()) {
            if n < 1900 {
                return Some(n);
            }
        }
    }
    None
}

fn nxnn_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)(?:^|[.\s_\-\[\(])(\d{1,2})x(\d{1,3})(?:[.\s_\-\]\)]|$)").ok())
        .as_ref()
}

fn fansub_ep_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^\[([^\]]+)\][\s_.]*(.+?)[\s_.]*[-–—][\s_.]*(\d{1,4})(?:v\d)?(?:[\[\(._\s-]|$)").ok()
    })
    .as_ref()
}

/// Unbracketed "Show Name - 001 [1080p]" or "Show_Name_-_01_(1080p)" inside anime/series folders
fn dash_ep_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^(.+?)[\s_.]+[-–—][\s_.]+(\d{1,4})(?:v\d)?(?:[\[\(._\s-]|$)").ok()
    })
    .as_ref()
}

fn season_folder_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)(?:season[\s._-]*(\d{1,2})|(\d{1,2})(?:st|nd|rd|th)\s+season|\bs(\d{1,2})\b)").ok()
    })
    .as_ref()
}

/// Matches a folder whose entire name is just a season container (e.g. "Season 1", "S02", "Season 01 [1080p]"),
/// NOT a show folder like "Attack on Titan Season 1 (2013)".
fn pure_season_folder_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)^(?:season[\s._-]*|s)\d{1,2}(?:[\s._-]*(?:complete|full|part[\s._-]*\d+|cour[\s._-]*\d+|\[[^\]]*\]|\([^)]*\)))*$").ok()
    })
    .as_ref()
}

/// Matches a folder whose entire name is a show-companion Specials/Movies/OVA container
fn pure_specials_folder_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)^(?:movies?|films?|ovas?|oads?|specials?|extras?|bonus|season[\s._-]*0+|s00?)(?:[\s._-]*(?:&|and)?[\s._-]*(?:movies?|ovas?|specials?|extras?|\[[^\]]*\]|\([^)]*\)))*$").ok()
    })
    .as_ref()
}

/// Matches trailing companion markers on a show folder name: e.g. "Attack on Titan Movies", "Naruto OVA", "Bleach Specials"
fn trailing_companion_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)[\s._:-]+(?:movies?(?:\s+collection)?|films?|ovas?|oads?|specials?|extras?)\s*$").ok()
    })
    .as_ref()
}

fn ep_only_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)(?:^|[.\s_\-\[\(])(?:e(?:p|pisode)?|ova|sp|special|#)[\s._-]*(\d{1,4})(?:[.\s_\-\]\)]|$)").ok()
    })
    .as_ref()
}

fn year_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?:^|[.\s_\-\(\[])((?:19|20)\d{2})(?:[.\s_\-\)\]]|$)").ok())
        .as_ref()
}

fn quality_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)\b(2160p|4k|1080p|720p|480p|bluray|bdrip|web-dl|webrip|hdrip|remux)\b").ok()
    })
    .as_ref()
}

fn anime_group_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)^\[(subsplease|erai-raws|horriblesubs|judas|ember|asw|commie|guzza|nyaa|clem|dkb|mtbb|damedesuyo|golumpa)\]").ok()
    })
    .as_ref()
}

fn junk_tail_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)\b(2160p|4k|1080p|720p|480p|bluray|bdrip|web-dl|webrip|hdrip|hdtv|remux|x264|x265|h264|h265|hevc|av1|10bit|hi10p|aac|ac3|dts|ddp5|flac|yify|rarbg|amzn|nf|proper|repack|extended|unrated|dual[\s._-]?audio|multi[\s._-]?sub|hindi|english|japanese)\b.*$").ok()
    })
    .as_ref()
}

/// Matches episode filenames that start with a leading episode number:
/// e.g. "00 - Pilot", "001 Puss Gets the Boot", "001-Ordinary Academy Life",
/// "05) Teresa of the Faint Smile", "06[BDrip]", "20A ME!ME!ME! Chronic", "01", "01v2"
fn leading_ep_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"^(\d{1,4})(?:v\d|[A-Za-z])?(?:(?:\s*[-._–—:\)]\s*|\s+|[\[\(]).*)?$").ok()
    })
    .as_ref()
}

/// Matches anime/show extras like "NCOP 1", "NCED 01", "OP1", "ED2", "PV", "Omake" inside a show folder
fn anime_extra_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)^(?:ncop|nced|op|ed|pv|cm|omake|menu|preview)(?:[\s._-]*(\d{1,2}))?(?:[\s._\-\[\(].*)?$").ok()
    })
    .as_ref()
}

/// Matches parenthetical TV/Anime folder suffixes like "(TV Series 1940–1967)", "(TV Cartoon 2021-2022)", "(2014)", "(Complete)"
fn folder_paren_meta_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)\s*\((?:tv\s*(?:series|cartoon|mini\s*series|show)?\s*)?(19\d{2}|20\d{2})[^)]*\).*$").ok()
    })
    .as_ref()
}

fn bracket_tag_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\s*\[[^\]]*\]").ok()).as_ref()
}

fn alpha_bucket_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)^(?:[a-z0-9]\s*[-–—]\s*[a-z0-9]|[a-z])$").ok())
        .as_ref()
}

/// Extracts trailing season/part/Roman-numeral markers from a folder or show title:
/// e.g. "Attack on Titan Season 2", "Demon Slayer S03", "86 Part 2", "Overlord 2nd Season",
/// "Attack on Titan The Final Season Part 2", "Overlord III"
fn trailing_season_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?:(?i:[\s._:-]+(?:season|s|part|cour)[\s._-]*(\d{1,2})(?:[\s._:-]+(?:part|cour)[\s._-]*\d{1,2})?|[\s._:-]+(\d{1,2})(?:st|nd|rd|th)\s+season(?:[\s._:-]+(?:part|cour)[\s._-]*\d{1,2})?|[\s._:-]+(?:the\s+)?final\s+season(?:[\s._:-]+(?:part|cour)[\s._-]*\d{1,2})?)|[\s._:-]+(II|III|IV))\s*$",
        )
        .ok()
    })
    .as_ref()
}

pub fn normalize_group_key(title: &str) -> String {
    let expanded = title.replace('&', " and ");
    expanded
        .chars()
        .map(|c| {
            if c.is_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                ' '
            }
        })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn extract_season_from_folder(folder: &str) -> Option<u16> {
    if let Some(caps) = season_folder_re().and_then(|re| re.captures(folder)) {
        return caps
            .get(1)
            .or_else(|| caps.get(2))
            .or_else(|| caps.get(3))
            .and_then(|m| m.as_str().parse::<u16>().ok());
    }
    None
}

/// Detects if this file sits inside a show's companion Movies / OVA / Specials folder:
/// - Either a subfolder like `Demon Slayer / Movies / Mugen Train.mkv` or `Naruto / OVA / Ep1.mkv`
/// - Or a named companion folder like `Attack on Titan Movies / Crimson Bow.mkv` (NOT generic roots like `English Movies` or `Anime Movies`)
fn detect_companion_show_folder(parent_folders: &[String]) -> Option<String> {
    let last = parent_folders.last()?;
    // Case 1: Subfolder is pure "Movies" / "OVA" / "Specials" / "Season 0" AND there is a real show folder above it
    if pure_specials_folder_re().map(|re| re.is_match(last.trim())).unwrap_or(false) {
        if parent_folders.len() >= 2 {
            if let Some(show_folder) = find_show_folder(&parent_folders[..parent_folders.len() - 1]) {
                return Some(show_folder);
            }
        }
        return None;
    }

    // Case 2: Folder itself is "<Show Name> Movies" / "<Show Name> OVA" / "<Show Name> Specials"
    // (Exclude generic category roots like "English Movies", "Hindi Movies", "3D Movies", "Anime Movies", etc.)
    if !is_generic_container_folder(last) {
        let trimmed = last.trim();
        let cleaned = bracket_tag_re()
            .map(|re| re.replace_all(trimmed, "").to_string())
            .unwrap_or_else(|| trimmed.to_string());
        if let Some(m) = trailing_companion_re().and_then(|re| re.find(&cleaned)) {
            let prefix = cleaned[..m.start()].trim();
            let prefix_low = prefix.to_ascii_lowercase();
            let is_generic_prefix = prefix.is_empty()
                || matches!(
                    prefix_low.as_str(),
                    "english"
                        | "hindi"
                        | "bangla"
                        | "bengali"
                        | "tamil"
                        | "telugu"
                        | "korean"
                        | "japanese"
                        | "chinese"
                        | "spanish"
                        | "french"
                        | "bollywood"
                        | "hollywood"
                        | "south indian"
                        | "dual audio"
                        | "3d"
                        | "4k"
                        | "hd"
                        | "uhd"
                        | "1080p"
                        | "720p"
                        | "anime"
                        | "animation"
                        | "animated"
                        | "cartoon"
                        | "documentary"
                        | "foreign"
                        | "classic"
                        | "old"
                        | "new"
                        | "latest"
                        | "all"
                );
            if !is_generic_prefix {
                return Some(prefix.to_string());
            }
        }
    }
    None
}

/// Strips leading release-group bracket tags like "[Cleo]", "[SubsPlease]", "[BDrip]"
fn strip_leading_brackets(s: &str) -> &str {
    let mut cur = s.trim_start();
    while cur.starts_with('[') {
        if let Some(end) = cur.find(']') {
            cur = cur[end + 1..].trim_start_matches(|c: char| c.is_whitespace() || c == '_' || c == '.');
        } else {
            break;
        }
    }
    cur
}

/// Returns true when the folder hierarchy clearly belongs to a TV Series / Anime / Cartoon library
/// (and NOT a standalone Movies library like "English Movies" or "Anime Movies").
fn is_episodic_folder_context(parent_folders: &[String]) -> bool {
    let mut saw_episodic = false;
    for f in parent_folders {
        let low = f.to_ascii_lowercase();
        if low.contains("anime movie") || low == "movies" || low.contains("english movie")
            || low.contains("hindi movie") || low.contains("3d movie") || low.contains("bangla movie")
        {
            return false;
        }
        if low.contains("tv series")
            || low.contains("tv show")
            || low.contains("tv cartoon")
            || low.contains("anime")
            || low.contains("cartoon")
            || low.contains("web series")
            || low.contains("k-drama")
            || low.contains("korean drama")
            || low == "series"
        {
            saw_episodic = true;
        }
    }
    saw_episodic
}

pub fn parse_media_filename(file_name: &str, parent_folders: &[String]) -> ParsedMedia {
    let stem = match file_name.rfind('.') {
        Some(idx) => &file_name[..idx],
        None => file_name,
    };
    let clean_stem = strip_leading_brackets(stem);

    let quality = quality_re()
        .and_then(|re| re.find(stem))
        .map(|m| m.as_str().to_string());
    let folder_hint = detect_folder_category(parent_folders);
    let is_anime_group = anime_group_re().map(|re| re.is_match(stem)).unwrap_or(false);

    let show_folder_info = find_show_folder_with_index(parent_folders);
    let show_folder_opt = show_folder_info.as_ref().map(|(_, name)| name.clone());
    let sub_after_show = show_folder_info
        .as_ref()
        .map(|(idx, _)| &parent_folders[idx + 1..])
        .unwrap_or(&[]);
    let subfolder_season = extract_subfolder_season_or_special(sub_after_show);
    let folder_season = subfolder_season.or_else(|| {
        parent_folders
            .iter()
            .rev()
            .find_map(|f| extract_season_from_folder(f))
    });
    let companion_show = detect_companion_show_folder(parent_folders);
    let in_episodic_folder = show_folder_opt.is_some()
        && (folder_season.is_some() || is_episodic_folder_context(parent_folders))
        && !is_movie_folder_context(parent_folders);

    // 0. Check fansub anime format: "[SubsPlease] Solo Leveling 2nd Season - 05 (1080p) [ABCD].mkv"
    // or "[Cleo]3-gatsu_no_Lion_-_01_(Dual Audio_10bit_BD1080p_x265).mkv"
    if !is_movie_folder_context(parent_folders) {
    if let Some(caps) = fansub_ep_re().and_then(|re| re.captures(stem)) {
        let raw_title = caps.get(2).map(|m| m.as_str()).unwrap_or(stem);
        let ep: Option<u16> = caps
            .get(3)
            .and_then(|m| m.as_str().parse::<u16>().ok())
            .filter(|&n| !(1900..=2099).contains(&n));
        if ep.is_some() {
        // If this fansub file sits inside a clear show folder (e.g. "March Comes in Like a Lion (TV Cartoon 2016-2018)"),
        // prefer the show folder's canonical title so Season 1 & Season 2 with different fansub romanizations always merge!
        let (title, year, folder_sn) = if let Some(ref sf) = show_folder_opt {
            if in_episodic_folder {
                let (ft, fy, fsn) = clean_folder_show_title(sf);
                if !ft.is_empty() {
                    (ft, fy, fsn)
                } else {
                    let (st, sn) = strip_trailing_season(raw_title);
                    (clean_title(if st.is_empty() { raw_title } else { &st }), None, sn)
                }
            } else {
                let (st, sn) = strip_trailing_season(raw_title);
                (clean_title(if st.is_empty() { raw_title } else { &st }), None, sn)
            }
        } else {
            let (st, sn) = strip_trailing_season(raw_title);
            (clean_title(if st.is_empty() { raw_title } else { &st }), None, sn)
        };
        let (_, title_sn) = strip_trailing_season(raw_title);
        let season = if companion_show.is_some() {
            Some(0)
        } else {
            folder_season.or(folder_sn).or(title_sn).or(Some(1))
        };
        let norm = normalize_group_key(&title);
        return ParsedMedia {
            kind: MediaKind::Episode,
            category: MediaCategory::Anime,
            tmdb_key: format!("tv:{norm}"),
            title,
            year,
            season,
            episode: ep,
            quality,
        };
        }
    }
    }

    // 1. Check for SxxExx, Season X Episode Y, NxNN, or folder-guided episodes
    let mut season: Option<u16> = None;
    let mut episode: Option<u16> = None;
    let mut split_at: Option<usize> = None;
    let mut use_folder_title = false;
    let mut is_companion_movie = false;

    if let Some(caps) = sxxexx_re().and_then(|re| re.captures(stem)) {
        season = caps
            .get(1)
            .or_else(|| caps.get(3))
            .and_then(|m| m.as_str().parse().ok());
        episode = caps
            .get(2)
            .or_else(|| caps.get(4))
            .and_then(|m| m.as_str().parse().ok());
        split_at = caps.get(0).map(|m| m.start());
        if in_episodic_folder {
            use_folder_title = true;
        }
    } else if let Some(caps) = nxnn_re().and_then(|re| re.captures(stem)) {
        season = caps.get(1).and_then(|m| m.as_str().parse().ok());
        episode = caps.get(2).and_then(|m| m.as_str().parse().ok());
        split_at = caps.get(0).map(|m| m.start());
        if in_episodic_folder {
            use_folder_title = true;
        }
    } else if companion_show.is_some() {
        // Movie, OVA, or Special inside a show's companion folder (e.g. "Demon Slayer/Movies/Mugen Train.mkv"
        // or "Attack on Titan Movies/01 Crimson Bow.mkv") -> Season 0 ("Movies & Specials") under that show!
        season = Some(0);
        if let Some(ecaps) = ep_only_re().and_then(|re| re.captures(clean_stem)) {
            episode = ecaps.get(1).and_then(|m| m.as_str().parse().ok());
        } else if let Some(lcaps) = leading_ep_re().and_then(|re| re.captures(clean_stem)) {
            episode = lcaps
                .get(1)
                .and_then(|m| m.as_str().parse::<u16>().ok())
                .filter(|&n| n < 1900);
        }
        if episode.is_none() {
            episode = Some(0);
        }
        use_folder_title = true;
        is_companion_movie = true;
    } else if let Some(s_num) = folder_season {
        season = Some(s_num);
        use_folder_title = show_folder_opt.is_some();
        if let Some(ecaps) = ep_only_re().and_then(|re| re.captures(clean_stem)) {
            episode = ecaps.get(1).and_then(|m| m.as_str().parse().ok());
        } else if let Some(dcaps) = dash_ep_re().and_then(|re| re.captures(clean_stem)) {
            if let Some(ep_num) = dcaps.get(2).and_then(|m| m.as_str().parse::<u16>().ok()) {
                if ep_num < 1900 {
                    episode = Some(ep_num);
                }
            }
        } else if let Some(lcaps) = leading_ep_re().and_then(|re| re.captures(clean_stem)) {
            if let Some(ep_num) = lcaps.get(1).and_then(|m| m.as_str().parse::<u16>().ok()) {
                if ep_num < 1900 {
                    episode = Some(ep_num);
                }
            }
        }
        // Any video inside a clear "Show / Season X" folder is ALWAYS an episode of that show!
        if episode.is_none() {
            episode = extract_episode_fallback(clean_stem);
        }
        if episode.is_none() && show_folder_opt.is_some() {
            episode = Some(0);
        }
    } else if in_episodic_folder {
        // Episode inside a TV/Anime series folder with no explicit "Season X" subfolder:
        // Always group under the show folder so unusual filenames never scatter as orphan cards!
        use_folder_title = true;
        if let Some(xcaps) = anime_extra_re().and_then(|re| re.captures(clean_stem)) {
            season = Some(0);
            episode = Some(
                xcaps
                    .get(1)
                    .and_then(|m| m.as_str().parse::<u16>().ok())
                    .unwrap_or(0),
            );
        } else if let Some(ecaps) = ep_only_re().and_then(|re| re.captures(clean_stem)) {
            if let Some(ep_num) = ecaps.get(1).and_then(|m| m.as_str().parse::<u16>().ok()) {
                season = Some(1);
                episode = Some(ep_num);
            }
        } else if let Some(dcaps) = dash_ep_re().and_then(|re| re.captures(clean_stem)) {
            if let Some(ep_num) = dcaps.get(2).and_then(|m| m.as_str().parse::<u16>().ok()) {
                if ep_num < 1900 {
                    season = Some(1);
                    episode = Some(ep_num);
                }
            }
        } else if let Some(lcaps) = leading_ep_re().and_then(|re| re.captures(clean_stem)) {
            if let Some(ep_num) = lcaps.get(1).and_then(|m| m.as_str().parse::<u16>().ok()) {
                if ep_num < 1900 {
                    season = Some(1);
                    episode = Some(ep_num);
                }
            }
        }
        if season.is_none() {
            season = Some(1);
            episode = extract_episode_fallback(clean_stem).or(Some(0));
        }
    }

    let is_episode = season.is_some() && episode.is_some();

    let mut candidate = if use_folder_title {
        String::new()
    } else if let Some(idx) = split_at {
        stem[..idx].to_string()
    } else {
        stem.to_string()
    };

    // Strip leading "[Group]" tag if present
    if candidate.trim_start().starts_with('[') {
        if let Some(end_bracket) = candidate.find(']') {
            candidate = candidate[end_bracket + 1..].to_string();
        }
    }

    let mut year: Option<u16> = None;

    if is_companion_movie {
        if let Some(ref show_folder) = companion_show {
            let (folder_title, folder_year, _) = clean_folder_show_title(show_folder);
            candidate = folder_title;
            year = folder_year;
        }
    } else if is_episode && (use_folder_title || clean_title(&candidate).is_empty()) {
        if let Some(show_folder) = find_show_folder(parent_folders) {
            let (folder_title, folder_year, folder_sn) = clean_folder_show_title(&show_folder);
            candidate = folder_title;
            if folder_year.is_some() {
                year = folder_year;
            }
            if let Some(sn) = folder_sn {
                if folder_season.is_none() || season == Some(1) {
                    season = Some(sn);
                }
            }
        }
    }

    // Also strip trailing "Season 2" / "2nd Season" / "Part 2" / "Final Season" / "II" from episode show titles
    // so separate season folders merge into one unified anime/series card
    if is_episode {
        let (stripped, title_sn) = strip_trailing_season(&candidate);
        if !stripped.is_empty() && stripped.len() < candidate.trim().len() {
            candidate = stripped;
        }
        if let Some(sn) = title_sn {
            if !is_companion_movie && season.unwrap_or(1) == 1 && folder_season.is_none() {
                season = Some(sn);
            }
        }
    }

    if year.is_none() {
        // Prefer the LAST year match so titles starting with a year ("2001 A Space Odyssey 1968",
        // "1917 2019", "Blade Runner 2049 2017") keep their title intact.
        if let Some(re) = year_re() {
            let matches: Vec<_> = re.captures_iter(&candidate).collect();
            let chosen = matches
                .iter()
                .rev()
                .find(|c| c.get(0).map(|m| m.start() > 0).unwrap_or(false))
                .or_else(|| matches.last());
            if let Some(ycaps) = chosen {
                if let Some(ym) = ycaps.get(1) {
                    year = ym.as_str().parse().ok();
                    if let Some(full) = ycaps.get(0) {
                        if full.start() > 0 {
                            candidate = candidate[..full.start()].to_string();
                        }
                    }
                }
            } else if let Some(ycaps) = re.captures_iter(stem).last() {
                year = ycaps.get(1).and_then(|m| m.as_str().parse().ok());
            }
        }
    }

    if let Some(re) = junk_tail_re() {
        candidate = re.replace(&candidate, "").to_string();
    }
    let title = clean_title(&candidate);
    let final_title = if title.is_empty() {
        clean_title(stem)
    } else {
        title
    };

    let category = if is_anime_group || folder_hint == Some(MediaCategory::Anime) {
        MediaCategory::Anime
    } else if let Some(hint) = folder_hint {
        hint
    } else if is_episode {
        MediaCategory::Series
    } else {
        MediaCategory::Movie
    };

    let kind = if is_episode {
        MediaKind::Episode
    } else if category == MediaCategory::Other {
        MediaKind::Other
    } else {
        MediaKind::Movie
    };

    let norm_key = normalize_group_key(&final_title);
    let tmdb_key = match kind {
        MediaKind::Episode => format!("tv:{norm_key}"),
        _ => match year {
            Some(y) => format!("movie:{norm_key}:{y}"),
            None => format!("movie:{norm_key}"),
        },
    };

    ParsedMedia {
        kind,
        category,
        title: final_title,
        year,
        season,
        episode,
        quality,
        tmdb_key,
    }
}

fn is_generic_container_folder(name: &str) -> bool {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return true;
    }
    if pure_season_folder_re().map(|re| re.is_match(trimmed)).unwrap_or(false)
        || pure_specials_folder_re().map(|re| re.is_match(trimmed)).unwrap_or(false)
    {
        return true;
    }
    if alpha_bucket_re().map(|re| re.is_match(trimmed)).unwrap_or(false) {
        return true;
    }
    // Pure year folders like "2012", "(1995)", "[2020]"
    let unparen = trimmed.trim_matches(|c| c == '(' || c == ')' || c == '[' || c == ']').trim();
    if unparen.len() == 4
        && unparen.chars().all(|c| c.is_ascii_digit())
        && (unparen.starts_with("19") || unparen.starts_with("20"))
    {
        return true;
    }
    let low = trimmed.to_ascii_lowercase();
    if low.starts_with("dhaka-flix")
        || low.contains("anime & cartoon")
        || low.contains("anime-tv series")
        || low.contains("tv series") && (low.contains('♥') || low.contains("—") || low.contains("a -"))
    {
        return true;
    }
    matches!(
        low.as_str(),
        "anime"
            | "anime series"
            | "anime movies"
            | "cartoons"
            | "cartoon"
            | "tv shows"
            | "tv series"
            | "series"
            | "web series"
            | "korean drama"
            | "k-drama"
            | "movies"
            | "english movies"
            | "hindi movies"
            | "bangla movies"
            | "south indian movies"
            | "animation movies"
            | "3d movies"
            | "specials"
            | "ova"
            | "ovas"
            | "oad"
            | "extras"
            | "bonus"
            | "dual audio"
            | "multi audio"
            | "eng sub"
            | "english sub"
            | "sub"
            | "dub"
            | "hindi"
            | "japanese"
            | "bd"
            | "bluray"
            | "blu-ray"
            | "web-dl"
            | "webrip"
            | "hevc"
            | "x265"
            | "x264"
            | "10bit"
            | "complete"
            | "batch"
            | "episodes"
            | "videos"
            | "1080p"
            | "720p"
            | "480p"
            | "4k"
            | "2160p"
    )
}

fn is_library_root_folder(name: &str) -> bool {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return true;
    }
    if alpha_bucket_re().map(|re| re.is_match(trimmed)).unwrap_or(false) {
        return true;
    }
    let low = trimmed.to_ascii_lowercase();
    if low.starts_with("dhaka-flix")
        || low.contains("anime & cartoon")
        || low.contains("anime-tv series")
        || (low.contains("tv series") && (low.contains('♥') || low.contains('★') || low.contains('♦') || low.contains("—") || low.contains("a -")))
    {
        return true;
    }
    matches!(
        low.as_str(),
        "anime"
            | "anime series"
            | "anime movies"
            | "cartoons"
            | "cartoon"
            | "tv shows"
            | "tv series"
            | "series"
            | "web series"
            | "korean drama"
            | "k-drama"
            | "english movies"
            | "hindi movies"
            | "bangla movies"
            | "south indian movies"
            | "animation movies"
            | "3d movies"
    )
}

/// Finds the canonical Show folder by walking TOP-DOWN right after the last library/bucket root
/// (e.g. after "Anime-TV Series ♦ N — S"), so nested arc/season subfolders like
/// "(2) Nodame Cantabile Paris-Hen", "03 - When They Cry-Kai (Season 2)", or "1 - Kanto League"
/// are treated as seasons/arcs of the parent show instead of separate shows!
fn find_show_folder_with_index(parent_folders: &[String]) -> Option<(usize, String)> {
    let start_idx = parent_folders
        .iter()
        .rposition(|f| is_library_root_folder(f))
        .map(|i| i + 1)
        .unwrap_or(0);

    for (offset, folder) in parent_folders[start_idx..].iter().enumerate() {
        if !is_generic_container_folder(folder) {
            return Some((start_idx + offset, folder.clone()));
        }
    }
    None
}

fn find_show_folder(parent_folders: &[String]) -> Option<String> {
    find_show_folder_with_index(parent_folders).map(|(_, name)| name)
}

fn leading_arc_season_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^\(?(\d{1,2})\)?(?:\s*[-._–—:\)]\s*|\s+)").ok())
        .as_ref()
}

/// Extracts season number (or 0 for OVA/Specials/Movies) from subfolders nested BELOW the show folder:
/// e.g. "03 - When They Cry-Kai (Season 2)" -> Some(2),
///      "04 - When They Cry-Rei (OVA-Part 1)" -> Some(0),
///      "(2) Nodame Cantabile Paris-Hen" -> Some(2),
///      "1 - Kanto League" -> Some(1).
fn extract_subfolder_season_or_special(subfolders: &[String]) -> Option<u16> {
    for sub in subfolders.iter().rev() {
        let low = sub.to_ascii_lowercase();
        let tokens: Vec<&str> = low
            .split(|c: char| !c.is_alphanumeric())
            .filter(|t| !t.is_empty())
            .collect();
        if pure_specials_folder_re().map(|re| re.is_match(sub.trim())).unwrap_or(false)
            || tokens.iter().any(|t| {
                matches!(
                    *t,
                    "ova" | "ovas" | "oad" | "oads" | "special" | "specials" | "movie" | "movies" | "extra" | "extras" | "bonus"
                )
            })
        {
            return Some(0);
        }
        if let Some(sn) = extract_season_from_folder(sub) {
            return Some(sn);
        }
        if let Some(caps) = leading_arc_season_re().and_then(|re| re.captures(sub.trim())) {
            if let Some(sn) = caps.get(1).and_then(|m| m.as_str().parse::<u16>().ok()) {
                return Some(sn);
            }
        }
    }
    None
}

fn strip_trailing_season(raw: &str) -> (String, Option<u16>) {
    if let Some(caps) = trailing_season_re().and_then(|re| re.captures(raw)) {
        let sn = caps
            .get(1)
            .or_else(|| caps.get(2))
            .and_then(|m| m.as_str().parse::<u16>().ok())
            .or_else(|| {
                caps.get(3).and_then(|m| match m.as_str().to_ascii_uppercase().as_str() {
                    "II" => Some(2),
                    "III" => Some(3),
                    "IV" => Some(4),
                    "V" => Some(5),
                    _ => None,
                })
            });
        if let Some(full) = caps.get(0) {
            let stripped = raw[..full.start()].trim().to_string();
            return (stripped, sn);
        }
    }
    (raw.trim().to_string(), None)
}

fn clean_folder_show_title(folder: &str) -> (String, Option<u16>, Option<u16>) {
    let mut s = folder.trim().to_string();
    let mut year: Option<u16> = None;

    if let Some(caps) = folder_paren_meta_re().and_then(|re| re.captures(&s)) {
        year = caps.get(1).and_then(|m| m.as_str().parse().ok());
        if let Some(full) = caps.get(0) {
            s = s[..full.start()].to_string();
        }
    }
    if let Some(re) = bracket_tag_re() {
        s = re.replace_all(&s, "").to_string();
    }
    let (s, sn) = strip_trailing_season(&s);
    (s.trim().to_string(), year, sn)
}

/// Returns true if the parent path is clearly a Movies library root (e.g. "English Movies", "3D Movies")
/// and NOT a TV/Anime series folder, preventing movies like "300 (2006)" or "3 Idiots" from being parsed as episodes.
fn is_movie_folder_context(parent_folders: &[String]) -> bool {
    let mut saw_movies = false;
    for f in parent_folders {
        let low = f.to_ascii_lowercase();
        if low.contains("anime")
            || low.contains("series")
            || low.contains("tv show")
            || low.contains("cartoon")
            || low.contains("drama")
            || low.contains("season")
        {
            return false;
        }
        if low.contains("movie") || low.contains("film") {
            saw_movies = true;
        }
    }
    saw_movies
}

fn detect_folder_category(parent_folders: &[String]) -> Option<MediaCategory> {
    for f in parent_folders {
        let low = f.to_ascii_lowercase();
        let tokens: Vec<&str> = low
            .split(|c: char| !c.is_alphanumeric())
            .filter(|t| !t.is_empty())
            .collect();
        if tokens.iter().any(|t| *t == "anime" || *t == "donghua") {
            return Some(MediaCategory::Anime);
        }
        if tokens
            .iter()
            .any(|t| *t == "documentary" || *t == "documentaries" || *t == "docs" || *t == "docu")
        {
            return Some(MediaCategory::Documentary);
        }
        if tokens.iter().any(|t| {
            matches!(
                *t,
                "tutorial"
                    | "tutorials"
                    | "course"
                    | "courses"
                    | "sport"
                    | "sports"
                    | "wwe"
                    | "ufc"
                    | "concert"
                    | "concerts"
                    | "other"
                    | "others"
                    | "misc"
            )
        }) {
            return Some(MediaCategory::Other);
        }
    }
    None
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
        assert_eq!(p.category, MediaCategory::Movie);
        assert_eq!(p.title, "Inception");
        assert_eq!(p.year, Some(2010));
        assert_eq!(p.quality.as_deref(), Some("1080p"));
        assert_eq!(p.tmdb_key, "movie:inception:2010");
    }

    #[test]
    fn parses_tv_episode_sxxexx() {
        let p = parse_media_filename("Breaking.Bad.S02E05.720p.WEB-DL.mkv", &[]);
        assert_eq!(p.kind, MediaKind::Episode);
        assert_eq!(p.category, MediaCategory::Series);
        assert_eq!(p.title, "Breaking Bad");
        assert_eq!(p.season, Some(2));
        assert_eq!(p.episode, Some(5));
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

    #[test]
    fn parses_fansub_anime_episode() {
        let p = parse_media_filename("[SubsPlease] Solo Leveling - 05 (1080p) [A1B2C3].mkv", &[]);
        assert_eq!(p.kind, MediaKind::Episode);
        assert_eq!(p.category, MediaCategory::Anime);
        assert_eq!(p.title, "Solo Leveling");
        assert_eq!(p.season, Some(1));
        assert_eq!(p.episode, Some(5));
        assert_eq!(p.quality.as_deref(), Some("1080p"));
    }

    #[test]
    fn parses_numbered_anime_episodes_from_show_folder() {
        let parents = vec![
            "DHAKA-FLIX-10".to_string(),
            "Anime & Cartoon TV Series".to_string(),
            "Anime-TV Series ♥ M — R".to_string(),
            "Pingu (TV Series 1990–2006)".to_string(),
        ];
        let p = parse_media_filename("001 Pingu is Introduced.mkv", &parents);
        assert_eq!(p.kind, MediaKind::Episode);
        assert_eq!(p.category, MediaCategory::Anime);
        assert_eq!(p.title, "Pingu");
        assert_eq!(p.year, Some(1990));
        assert_eq!(p.season, Some(1));
        assert_eq!(p.episode, Some(1));
        assert_eq!(p.tmdb_key, "tv:pingu");

        let parents2 = vec![
            "Anime & Cartoon TV Series".to_string(),
            "Grisaia no Kajitsu (TV Series 2014) [720p]".to_string(),
        ];
        let p2 = parse_media_filename("001-Ordinary Academy Life.mkv", &parents2);
        assert_eq!(p2.kind, MediaKind::Episode);
        assert_eq!(p2.category, MediaCategory::Anime);
        assert_eq!(p2.title, "Grisaia no Kajitsu");
        assert_eq!(p2.episode, Some(1));

        // Separate season folders with the same anime name merge into one tv: key with distinct seasons
        let s1_parents = vec!["Anime".to_string(), "Attack on Titan Season 1 (2013)".to_string()];
        let s2_parents = vec!["Anime".to_string(), "Attack on Titan 2nd Season (2017)".to_string()];
        let ep1 = parse_media_filename("01 - To You.mkv", &s1_parents);
        let ep2 = parse_media_filename("01 - Beast Titan.mkv", &s2_parents);
        assert_eq!(ep1.tmdb_key, ep2.tmdb_key);
        assert_eq!(ep1.season, Some(1));
        assert_eq!(ep2.season, Some(2));
    }

    #[test]
    fn merges_seasons_movies_ovas_and_bare_numbers() {
        // 1. Bare numbered episodes inside nested quality/season folders
        let bare_p = vec![
            "Anime".to_string(),
            "Demon Slayer (2019)".to_string(),
            "Season 2".to_string(),
            "1080p".to_string(),
            "Dual Audio".to_string(),
        ];
        let ep = parse_media_filename("01.mkv", &bare_p);
        assert_eq!(ep.kind, MediaKind::Episode);
        assert_eq!(ep.tmdb_key, "tv:demon slayer");
        assert_eq!(ep.season, Some(2));
        assert_eq!(ep.episode, Some(1));

        // 2. Companion Movies subfolder attaches to parent show under Season 0 (Movies & Specials)
        let mov_p = vec![
            "Anime".to_string(),
            "Demon Slayer (2019)".to_string(),
            "Movies".to_string(),
        ];
        let mov = parse_media_filename("Mugen Train (2020) 1080p.mkv", &mov_p);
        assert_eq!(mov.kind, MediaKind::Episode);
        assert_eq!(mov.tmdb_key, "tv:demon slayer");
        assert_eq!(mov.season, Some(0));

        // 3. Separate "<Show> Movies" folder merges with the main show under Season 0
        let aot_mov_p = vec!["Anime".to_string(), "Attack on Titan Movies".to_string()];
        let aot_mov = parse_media_filename("Crimson Bow and Arrow.mkv", &aot_mov_p);
        assert_eq!(aot_mov.kind, MediaKind::Episode);
        assert_eq!(aot_mov.tmdb_key, "tv:attack on titan");
        assert_eq!(aot_mov.season, Some(0));

        // 4. Standalone movie in generic "English Movies" or "Anime Movies" MUST stay MediaKind::Movie
        let standalone_p = vec!["Anime Movies".to_string()];
        let standalone = parse_media_filename("Your Name (2016) 1080p.mkv", &standalone_p);
        assert_eq!(standalone.kind, MediaKind::Movie);
        assert_eq!(standalone.tmdb_key, "movie:your name:2016");

        // 5. Fansub multi-season merging + Roman numeral seasons
        let f1 = parse_media_filename("[SubsPlease] Jujutsu Kaisen - 01 (1080p).mkv", &[]);
        let f2 = parse_media_filename("[SubsPlease] Jujutsu Kaisen 2nd Season - 01 (1080p).mkv", &[]);
        assert_eq!(f1.tmdb_key, f2.tmdb_key);
        assert_eq!(f1.season, Some(1));
        assert_eq!(f2.season, Some(2));

        let ov2 = parse_media_filename("01.mkv", &["Anime".to_string(), "Overlord II".to_string()]);
        let ov3 = parse_media_filename("01.mkv", &["Anime".to_string(), "Overlord III".to_string()]);
        assert_eq!(ov2.tmdb_key, "tv:overlord");
        assert_eq!(ov3.tmdb_key, "tv:overlord");
        assert_eq!(ov2.season, Some(2));
        assert_eq!(ov3.season, Some(3));

        // 6. "&" vs "and" normalization
        assert_eq!(normalize_group_key("Tom & Jerry"), normalize_group_key("Tom and Jerry"));

        // 7. Paren separators, tight tags, lettered episodes, and NCOP/NCED extras
        let claymore = vec!["Anime".to_string(), "Claymore (2007)".to_string()];
        let c1 = parse_media_filename("05) Teresa of the Faint Smile.mkv", &claymore);
        let c2 = parse_media_filename("06[BDrip].mkv", &claymore);
        let c3 = parse_media_filename("20A ME!ME!ME! Chronic.mkv", &claymore);
        let c4 = parse_media_filename("NCOP 1 [1080p].mkv", &claymore);
        assert_eq!(c1.tmdb_key, "tv:claymore");
        assert_eq!(c1.episode, Some(5));
        assert_eq!(c2.tmdb_key, "tv:claymore");
        assert_eq!(c2.episode, Some(6));
        assert_eq!(c3.tmdb_key, "tv:claymore");
        assert_eq!(c3.episode, Some(20));
        assert_eq!(c4.tmdb_key, "tv:claymore");
        assert_eq!(c4.season, Some(0));

        // 8. Real DhakaFlix paths: [Cleo]3-gatsu_no_Lion_-_01_..., [Group] 09 [BDrip], and [cLT] 009-1 - S01E01
        let march_s1 = vec![
            "DHAKA-FLIX-10".to_string(),
            "Anime & Cartoon TV Series".to_string(),
            "Anime-TV Series ♥  G  —  M".to_string(),
            "March Comes in Like a Lion (TV Cartoon 2016–2018) 1080p [Dual Audio]".to_string(),
            "Season 1".to_string(),
        ];
        let m1 = parse_media_filename(
            "[Cleo]3-gatsu_no_Lion_-_01_(Dual Audio_10bit_BD1080p_x265).mkv",
            &march_s1,
        );
        assert_eq!(m1.kind, MediaKind::Episode);
        assert_eq!(m1.category, MediaCategory::Anime);
        assert_eq!(m1.title, "March Comes in Like a Lion");
        assert_eq!(m1.tmdb_key, "tv:march comes in like a lion");
        assert_eq!(m1.season, Some(1));
        assert_eq!(m1.episode, Some(1));

        let bd_show = vec![
            "DHAKA-FLIX-10".to_string(),
            "Anime & Cartoon TV Series".to_string(),
            "Anime-TV Series ♥  A  —  F".to_string(),
            "Angel Beats (TV Cartoon 2010) 1080p".to_string(),
        ];
        let b1 = parse_media_filename("[BDrip] 09.mkv", &bd_show);
        assert_eq!(b1.kind, MediaKind::Episode);
        assert_eq!(b1.title, "Angel Beats");
        assert_eq!(b1.tmdb_key, "tv:angel beats");
        assert_eq!(b1.episode, Some(9));

        // 9. Nested arc / season / OVA subfolders under ONE canonical show folder (top-down show resolution)
        let nodame_1 = vec![
            "DHAKA-FLIX-10".to_string(),
            "Anime & Cartoon TV Series".to_string(),
            "Anime-TV Series ♦  N  —  S".to_string(),
            "Nodame kantabire (TV Cartoon 2007– ) 720p".to_string(),
            "1) Nodame Cantabile".to_string(),
        ];
        let nodame_2 = vec![
            "DHAKA-FLIX-10".to_string(),
            "Anime & Cartoon TV Series".to_string(),
            "Anime-TV Series ♦  N  —  S".to_string(),
            "Nodame kantabire (TV Cartoon 2007– ) 720p".to_string(),
            "(2) Nodame Cantabile Paris-Hen".to_string(),
        ];
        let nodame_3 = vec![
            "DHAKA-FLIX-10".to_string(),
            "Anime & Cartoon TV Series".to_string(),
            "Anime-TV Series ♦  N  —  S".to_string(),
            "Nodame kantabire (TV Cartoon 2007– ) 720p".to_string(),
            "(3) Nodame Cantabile Finale".to_string(),
        ];
        let n1 = parse_media_filename("01.mkv", &nodame_1);
        let n2 = parse_media_filename("01.mkv", &nodame_2);
        let n3 = parse_media_filename("01.mkv", &nodame_3);
        assert_eq!(n1.tmdb_key, "tv:nodame kantabire");
        assert_eq!(n2.tmdb_key, "tv:nodame kantabire");
        assert_eq!(n3.tmdb_key, "tv:nodame kantabire");
        assert_eq!(n1.season, Some(1));
        assert_eq!(n2.season, Some(2));
        assert_eq!(n3.season, Some(3));

        let higu_s2 = vec![
            "DHAKA-FLIX-10".to_string(),
            "Anime & Cartoon TV Series".to_string(),
            "Anime-TV Series ♥  G  —  M".to_string(),
            "Higurashi When They Cry (TV Series 2006–)".to_string(),
            "03 - When They Cry-Kai (Season 2)".to_string(),
        ];
        let higu_ova = vec![
            "DHAKA-FLIX-10".to_string(),
            "Anime & Cartoon TV Series".to_string(),
            "Anime-TV Series ♥  G  —  M".to_string(),
            "Higurashi When They Cry (TV Series 2006–)".to_string(),
            "04 - When They Cry-Rei (OVA-Part 1)".to_string(),
        ];
        let h2 = parse_media_filename("01.mkv", &higu_s2);
        let hova = parse_media_filename("01.mkv", &higu_ova);
        assert_eq!(h2.tmdb_key, "tv:higurashi when they cry");
        assert_eq!(hova.tmdb_key, "tv:higurashi when they cry");
        assert_eq!(h2.season, Some(2));
        assert_eq!(hova.season, Some(0));

        // 10. Multi-part / Cour / trailing episode numbers: S02Part1E38, S02Part2E48, Show 05 [1080p]
        let rmji = vec![
            "Anime".to_string(),
            "A Record of a Mortal's Journey to Immortality".to_string(),
            "Season 2".to_string(),
        ];
        let r1 = parse_media_filename(
            "A.Record.Of.A.Mortals.Journey.To.Immortality.(Fanren.Xiu.Xian.Zhuan.Modao.Zhengfeng).S02Part1E38.mkv",
            &rmji,
        );
        let r2 = parse_media_filename(
            "A.Record.Of.A.Mortals.Journey.To.Immortality.(Fanren.Xiu.Xian.Zhuan.Zai.Bie.Tiannan).S02Part2E48.mkv",
            &rmji,
        );
        let r3 = parse_media_filename("Random Show Name 14 [1080p] [ABCD].mkv", &rmji);
        assert_eq!(r1.season, Some(2));
        assert_eq!(r1.episode, Some(38));
        assert_eq!(r2.season, Some(2));
        assert_eq!(r2.episode, Some(48));
        assert_eq!(r3.season, Some(2));
        assert_eq!(r3.episode, Some(14));
    }
}

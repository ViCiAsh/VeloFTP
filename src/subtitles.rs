use anyhow::{anyhow, Result};
use regex::Regex;
use reqwest::Client;
use serde::Deserialize;
use std::path::PathBuf;
use std::sync::OnceLock;

#[derive(Debug, Clone)]
pub struct OnlineSubtitleHit {
    pub file_id: String,
    pub label: String,
    #[allow(dead_code)]
    pub language: String,
}

#[derive(Deserialize)]
struct OsSearchResp {
    #[serde(default)]
    data: Vec<OsItem>,
}

#[derive(Deserialize)]
struct OsItem {
    attributes: OsAttrs,
}

#[derive(Deserialize)]
struct OsAttrs {
    #[serde(default)]
    language: Option<String>,
    #[serde(default)]
    release: Option<String>,
    #[serde(default)]
    files: Vec<OsFile>,
}

#[derive(Deserialize)]
struct OsFile {
    file_id: u64,
    #[serde(default)]
    file_name: Option<String>,
}

#[derive(Deserialize)]
struct OsDownloadResp {
    link: String,
}

pub async fn search_online_subtitles(
    query: &str,
    api_key: &str,
) -> Result<Vec<OnlineSubtitleHit>> {
    let api_key = api_key.trim();
    if api_key.is_empty() {
        return Err(anyhow!(
            "Add a free OpenSubtitles.com API key in Settings to search online subtitles"
        ));
    }

    let client = Client::builder()
        .timeout(std::time::Duration::from_secs(15))
        .user_agent("VeloFTP v1.1")
        .build()?;
    let resp = client
        .get("https://api.opensubtitles.com/api/v1/subtitles")
        .header("Api-Key", api_key)
        .query(&[("query", query.trim()), ("languages", "en,bn,hi,ja")])
        .send()
        .await?;

    if !resp.status().is_success() {
        return Err(anyhow!("OpenSubtitles returned HTTP {}", resp.status()));
    }

    let parsed: OsSearchResp = resp.json().await?;
    let mut hits = Vec::new();
    for item in parsed.data.into_iter().take(12) {
        let lang = item
            .attributes
            .language
            .unwrap_or_else(|| "en".to_string())
            .to_uppercase();
        if let Some(f) = item.attributes.files.into_iter().next() {
            let name = item
                .attributes
                .release
                .or(f.file_name)
                .unwrap_or_else(|| format!("Subtitle #{}", f.file_id));
            hits.push(OnlineSubtitleHit {
                file_id: f.file_id.to_string(),
                label: format!("[{lang}] {name}"),
                language: lang,
            });
        }
    }
    Ok(hits)
}

pub async fn download_online_subtitle(
    file_id: &str,
    api_key: &str,
    cache_dir: PathBuf,
) -> Result<PathBuf> {
    let api_key = api_key.trim();
    let fid: u64 = file_id.parse()?;
    let client = Client::builder()
        .timeout(std::time::Duration::from_secs(15))
        .user_agent("VeloFTP v1.1")
        .build()?;

    let resp = client
        .post("https://api.opensubtitles.com/api/v1/download")
        .header("Api-Key", api_key)
        .json(&serde_json::json!({ "file_id": fid }))
        .send()
        .await?;

    if !resp.status().is_success() {
        return Err(anyhow!("Download link error: HTTP {}", resp.status()));
    }

    let dl: OsDownloadResp = resp.json().await?;
    let srt_resp = client.get(&dl.link).send().await?;
    if !srt_resp.status().is_success() {
        return Err(anyhow!(
            "Subtitle file download error: HTTP {}",
            srt_resp.status()
        ));
    }
    let srt_bytes = srt_resp.bytes().await?;
    tokio::fs::create_dir_all(&cache_dir).await?;
    let dest = cache_dir.join(format!("opensub_{fid}.srt"));
    tokio::fs::write(&dest, &srt_bytes).await?;
    Ok(dest)
}

#[derive(Debug, Clone)]
pub struct SubtitleCue {
    pub start_secs: f64,
    pub end_secs: f64,
    pub text: String,
}

fn html_tag_re() -> Option<&'static Regex> {
    static RE: OnceLock<Option<Regex>> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"<[^>]+>|\{\\[^}]+\}").ok())
        .as_ref()
}

fn clean_subtitle_text(raw: &str) -> String {
    let with_newlines = raw.replace("\\N", "\n").replace("\\n", "\n");
    let stripped = match html_tag_re() {
        Some(re) => re.replace_all(&with_newlines, "").into_owned(),
        None => with_newlines,
    };
    stripped
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&nbsp;", " ")
        .lines()
        .map(|l| l.trim())
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

pub fn parse_subtitles(raw: &str) -> Vec<SubtitleCue> {
    let cleaned = raw
        .trim_start_matches('\u{feff}')
        .replace("\r\n", "\n")
        .replace('\r', "\n");

    // Check for native ASS/SSA format first
    if cleaned.contains("\nDialogue:") || cleaned.starts_with("Dialogue:") {
        let ass_cues = parse_ass_subtitles(&cleaned);
        if !ass_cues.is_empty() {
            return ass_cues;
        }
    }

    let lines: Vec<&str> = cleaned.lines().collect();
    let mut cues = Vec::new();
    let mut i = 0;

    while i < lines.len() {
        let line = lines[i].trim();
        if let Some((start_secs, end_secs)) = parse_timing_line(line) {
            i += 1;
            let mut text_lines = Vec::new();
            while i < lines.len() {
                let cur = lines[i].trim();
                if cur.is_empty() {
                    break;
                }
                // Stop if this line is a new timing line
                if parse_timing_line(cur).is_some() {
                    break;
                }
                // Stop if this line is a numeric cue index immediately followed by a timing line
                if cur.chars().all(|c| c.is_ascii_digit())
                    && i + 1 < lines.len()
                    && parse_timing_line(lines[i + 1].trim()).is_some()
                {
                    break;
                }
                text_lines.push(cur);
                i += 1;
            }
            let plain = clean_subtitle_text(&text_lines.join("\n"));
            if !plain.is_empty() && end_secs > start_secs {
                cues.push(SubtitleCue {
                    start_secs,
                    end_secs,
                    text: plain,
                });
            }
        } else {
            i += 1;
        }
    }

    cues.sort_by(|a, b| {
        a.start_secs
            .partial_cmp(&b.start_secs)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    cues
}

fn parse_timing_line(line: &str) -> Option<(f64, f64)> {
    let (start_s, end_s) = line.split_once("-->")?;
    let end_clean = end_s.split_whitespace().next().unwrap_or(end_s);
    let start_secs = parse_timestamp(start_s.trim())?;
    let end_secs = parse_timestamp(end_clean.trim())?;
    Some((start_secs, end_secs))
}

fn parse_ass_subtitles(cleaned: &str) -> Vec<SubtitleCue> {
    let mut cues = Vec::new();
    for line in cleaned.lines() {
        let Some(rest) = line.trim().strip_prefix("Dialogue:") else {
            continue;
        };
        // Standard ASS Dialogue: Layer,Start,End,Style,Name,MarginL,MarginR,MarginV,Effect,Text
        let parts: Vec<&str> = rest.splitn(10, ',').collect();
        if parts.len() < 10 {
            continue;
        }
        let (Some(start_secs), Some(end_secs)) = (
            parse_timestamp(parts[1].trim()),
            parse_timestamp(parts[2].trim()),
        ) else {
            continue;
        };
        let plain = clean_subtitle_text(parts[9]);
        if !plain.is_empty() && end_secs > start_secs {
            cues.push(SubtitleCue {
                start_secs,
                end_secs,
                text: plain,
            });
        }
    }
    cues.sort_by(|a, b| {
        a.start_secs
            .partial_cmp(&b.start_secs)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    cues
}

pub fn active_subtitle_at(cues: &[SubtitleCue], time_secs: f64) -> String {
    if cues.is_empty() || time_secs < 0.0 {
        return String::new();
    }

    // Binary search for last cue with start_secs <= time_secs
    let idx = cues.partition_point(|c| c.start_secs <= time_secs);
    if idx == 0 {
        return String::new();
    }

    // Generous backwards window so long/overlapping dialogue & signs are never dropped
    let start_check = idx.saturating_sub(64);
    let mut active: Vec<&str> = Vec::new();
    for cue in &cues[start_check..idx] {
        if time_secs >= cue.start_secs && time_secs <= cue.end_secs {
            if !active.contains(&cue.text.as_str()) {
                active.push(cue.text.as_str());
            }
        }
    }
    active.join("\n")
}

fn parse_timestamp(s: &str) -> Option<f64> {
    let normalized = s.replace(',', ".");
    let parts: Vec<&str> = normalized.split(':').collect();
    match parts.as_slice() {
        [h, m, sec] => {
            let hh: f64 = h.parse().ok()?;
            let mm: f64 = m.parse().ok()?;
            let ss: f64 = sec.parse().ok()?;
            Some(hh * 3600.0 + mm * 60.0 + ss)
        }
        [m, sec] => {
            let mm: f64 = m.parse().ok()?;
            let ss: f64 = sec.parse().ok()?;
            Some(mm * 60.0 + ss)
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_srt_and_looks_up_active_cue() {
        let srt = "1\n00:00:01,500 --> 00:00:04,000\n<i>Hello &amp; world!</i>\n   \n2\n00:00:05,000 --> 00:00:07,200\nLine one\nLine two\n3\n00:00:08,000 --> 00:00:10,000\nNo blank line before me\n";
        let cues = parse_subtitles(srt);
        assert_eq!(cues.len(), 3);
        assert_eq!(active_subtitle_at(&cues, 2.0), "Hello & world!");
        assert_eq!(active_subtitle_at(&cues, 4.5), "");
        assert_eq!(active_subtitle_at(&cues, 6.0), "Line one\nLine two");
        assert_eq!(active_subtitle_at(&cues, 9.0), "No blank line before me");
    }

    #[test]
    fn parses_ass_dialogue_lines() {
        let ass = "[Events]\nDialogue: 0,0:00:10.00,0:00:14.50,Default,,0,0,0,,{\\i1}Hello\\NWorld{\\i0}\n";
        let cues = parse_subtitles(ass);
        assert_eq!(cues.len(), 1);
        assert_eq!(active_subtitle_at(&cues, 12.0), "Hello\nWorld");
    }
}

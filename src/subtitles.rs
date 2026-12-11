use regex::Regex;
use std::sync::OnceLock;

#[derive(Debug, Clone)]
pub struct SubtitleCue {
    pub start_secs: f64,
    pub end_secs: f64,
    pub text: String,
}

fn html_tag_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"<[^>]+>|\{\\[^}]+\}").unwrap())
}

pub fn parse_subtitles(raw: &str) -> Vec<SubtitleCue> {
    let cleaned = raw.trim_start_matches('\u{feff}').replace("\r\n", "\n");
    let mut cues = Vec::new();

    for block in cleaned.split("\n\n") {
        let lines: Vec<&str> = block.lines().map(|l| l.trim()).filter(|l| !l.is_empty()).collect();
        if lines.is_empty() {
            continue;
        }

        // Find line containing "-->"
        let Some(arrow_idx) = lines.iter().position(|l| l.contains("-->")) else {
            continue;
        };

        let timing_line = lines[arrow_idx];
        let Some((start_s, end_s)) = timing_line.split_once("-->") else {
            continue;
        };

        let end_clean = end_s.split_whitespace().next().unwrap_or(end_s);
        let (Some(start_secs), Some(end_secs)) =
            (parse_timestamp(start_s.trim()), parse_timestamp(end_clean.trim()))
        else {
            continue;
        };

        let text_lines = &lines[arrow_idx + 1..];
        if text_lines.is_empty() {
            continue;
        }
        let joined = text_lines.join("\n");
        let plain = html_tag_re().replace_all(&joined, "").trim().to_string();
        if !plain.is_empty() {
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

    // Check a small window backwards in case of overlapping cues
    let start_check = idx.saturating_sub(4);
    let mut active = Vec::new();
    for cue in &cues[start_check..idx] {
        if time_secs >= cue.start_secs && time_secs <= cue.end_secs {
            active.push(cue.text.as_str());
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
        let srt = "1\n00:00:01,500 --> 00:00:04,000\n<i>Hello world!</i>\n\n2\n00:00:05,000 --> 00:00:07,200\nLine one\nLine two\n";
        let cues = parse_subtitles(srt);
        assert_eq!(cues.len(), 2);
        assert_eq!(active_subtitle_at(&cues, 2.0), "Hello world!");
        assert_eq!(active_subtitle_at(&cues, 4.5), "");
        assert_eq!(active_subtitle_at(&cues, 6.0), "Line one\nLine two");
    }
}

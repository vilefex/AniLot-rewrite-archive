//! Субтитры: парсеры WebVTT / SRT / ASS(SSA) и поиск ссылок на дорожки в страницах источников
//! (`<track>`, PlayerJS `subtitle`, прямые `.vtt/.srt/.ass`). Дорожки, объявленные в HLS-манифесте,
//! отдаёт нативный плеер.

use crate::streams::Headers;
use crate::util::{absolutize, decode_body, http, AniError, Result};
use regex::Regex;

#[derive(Clone, Debug, PartialEq)]
pub struct Cue {
    pub start: f64,
    pub end: f64,
    pub text: String,
}

#[derive(Clone, Debug, Default)]
pub struct SubtitleRef {
    pub label: String,
    pub url: String,
    pub headers: Headers,
}

#[derive(Clone, Debug, Default)]
pub struct SubtitleTrack {
    pub label: String,
    pub cues: Vec<Cue>,
}

impl SubtitleTrack {
    pub async fn load(r: &SubtitleRef) -> Result<SubtitleTrack> {
        let mut req = http().get(&r.url);
        for (k, v) in &r.headers {
            req = req.header(k.as_str(), v.as_str());
        }
        let resp = req.send().await?;
        if !resp.status().is_success() {
            return Err(AniError::Http(resp.status().as_u16()));
        }
        let text = decode_body(&resp.bytes().await?);
        let cues = parse(&text);
        if cues.is_empty() {
            return Err(AniError::Parse("в файле субтитров нет реплик".into()));
        }
        Ok(SubtitleTrack { label: r.label.clone(), cues })
    }

    /// Текст на момент `t` (секунды). Бинарный поиск по времени начала + проверка перекрытий.
    pub fn text_at(&self, t: f64) -> Option<String> {
        let idx = self.cues.partition_point(|c| c.start <= t);
        let mut parts: Vec<&str> = Vec::new();
        for c in self.cues[..idx].iter().rev().take(6) {
            if t < c.end {
                parts.push(&c.text);
            }
        }
        if parts.is_empty() {
            None
        } else {
            parts.reverse();
            Some(parts.join("\n"))
        }
    }
}

fn strip_tags(s: &str) -> String {
    let re = Regex::new(r"<[^>]+>|\{[^}]*\}").unwrap();
    re.replace_all(s, "").replace("&nbsp;", " ").replace("&amp;", "&").replace("&lt;", "<").replace("&gt;", ">").trim().to_string()
}

/// `HH:MM:SS.mmm`, `MM:SS.mmm`, `H:MM:SS.cc`, с запятой или точкой.
pub fn parse_timestamp(s: &str) -> Option<f64> {
    let s = s.trim().replace(',', ".");
    let parts: Vec<&str> = s.split(':').collect();
    let nums: Option<Vec<f64>> = parts.iter().map(|p| p.trim().parse::<f64>().ok()).collect();
    let nums = nums?;
    match nums.len() {
        3 => Some(nums[0] * 3600.0 + nums[1] * 60.0 + nums[2]),
        2 => Some(nums[0] * 60.0 + nums[1]),
        _ => None,
    }
}

fn parse_timing_blocks(text: &str) -> Vec<Cue> {
    let text = text.replace("\r\n", "\n").replace('\r', "\n");
    let mut cues = Vec::new();
    for block in text.split("\n\n") {
        let lines: Vec<&str> = block.lines().collect();
        let Some(i) = lines.iter().position(|l| l.contains("-->")) else { continue };
        let mut it = lines[i].split("-->");
        let (Some(a), Some(b)) = (it.next(), it.next()) else { continue };
        let b = b.trim().split_whitespace().next().unwrap_or("");
        let (Some(start), Some(end)) = (parse_timestamp(a), parse_timestamp(b)) else { continue };
        let body = strip_tags(&lines[i + 1..].join("\n"));
        if !body.is_empty() {
            cues.push(Cue { start, end, text: body });
        }
    }
    cues
}

pub fn parse_vtt(text: &str) -> Vec<Cue> {
    parse_timing_blocks(text.trim_start_matches('\u{feff}'))
}

pub fn parse_srt(text: &str) -> Vec<Cue> {
    parse_timing_blocks(text.trim_start_matches('\u{feff}'))
}

pub fn parse_ass(text: &str) -> Vec<Cue> {
    let mut cues = Vec::new();
    let mut in_events = false;
    let mut cols: Vec<String> = Vec::new();
    for line in text.trim_start_matches('\u{feff}').lines() {
        let l = line.trim();
        if l.starts_with('[') {
            in_events = l.eq_ignore_ascii_case("[events]");
            continue;
        }
        if !in_events {
            continue;
        }
        if let Some(f) = l.strip_prefix("Format:") {
            cols = f.split(',').map(|c| c.trim().to_lowercase()).collect();
        } else if let Some(d) = l.strip_prefix("Dialogue:") {
            if cols.is_empty() {
                continue;
            }
            let fields: Vec<&str> = d.splitn(cols.len(), ',').collect();
            if fields.len() < cols.len() {
                continue;
            }
            let get = |name: &str| cols.iter().position(|c| c == name).map(|i| fields[i]);
            let (Some(s), Some(e), Some(t)) = (get("start"), get("end"), get("text")) else { continue };
            let (Some(start), Some(end)) = (parse_timestamp(s), parse_timestamp(e)) else { continue };
            let body = strip_tags(&t.replace("\\N", "\n").replace("\\n", "\n").replace("\\h", " "));
            if !body.is_empty() {
                cues.push(Cue { start, end, text: body });
            }
        }
    }
    cues
}

/// Определяет формат и возвращает реплики по возрастанию времени начала.
pub fn parse(text: &str) -> Vec<Cue> {
    let t = text.trim_start_matches('\u{feff}');
    let mut cues = if t.contains("[Events]") {
        parse_ass(t)
    } else {
        parse_timing_blocks(t)
    };
    cues.sort_by(|a, b| a.start.partial_cmp(&b.start).unwrap_or(std::cmp::Ordering::Equal));
    cues
}

/// Ищет ссылки на файлы субтитров в тексте страницы/JSON.
pub fn find_tracks(text: &str, base: &str) -> Vec<SubtitleRef> {
    let text = text.replace("\\/", "/");
    let mut out: Vec<SubtitleRef> = Vec::new();
    let mut push = |label: String, url: String| {
        let abs = absolutize(&url, base);
        if !out.iter().any(|r| r.url == abs) {
            let mut headers = Headers::new();
            headers.insert("Referer".into(), base.to_string());
            headers.insert("User-Agent".into(), crate::util::BROWSER_UA.into());
            out.push(SubtitleRef { label: if label.is_empty() { format!("Дорожка {}", out.len() + 1) } else { label }, url: abs, headers });
        }
    };

    // <track kind="subtitles" src="…" label="…">
    let track = Regex::new(r#"(?is)<track\b[^>]*>"#).unwrap();
    let src_re = Regex::new(r#"(?i)\bsrc\s*=\s*["']([^"']+)["']"#).unwrap();
    let label_re = Regex::new(r#"(?i)\blabel\s*=\s*["']([^"']*)["']"#).unwrap();
    for m in track.find_iter(&text) {
        let tag = m.as_str();
        if let Some(src) = src_re.captures(tag) {
            push(label_re.captures(tag).map(|l| l[1].to_string()).unwrap_or_default(), src[1].to_string());
        }
    }
    // PlayerJS: "subtitle":"[Русский]https://…vtt,[English]https://…vtt"
    let pjs = Regex::new(r#"(?i)"?subtitle"?\s*:\s*"([^"]+)""#).unwrap();
    for c in pjs.captures_iter(&text) {
        for part in c[1].split(',') {
            let part = part.trim();
            if let Some(rest) = part.strip_prefix('[') {
                if let Some((label, url)) = rest.split_once(']') {
                    push(label.to_string(), url.trim().to_string());
                    continue;
                }
            }
            if part.starts_with("http") || part.starts_with("//") {
                push(String::new(), part.to_string());
            }
        }
    }
    // Любые прямые ссылки
    let bare = Regex::new(r#"(?i)((?:https?:)?//[^"'\s<>\\]+?\.(?:vtt|srt|ass|ssa)(?:\?[^"'\s<>\\]*)?)"#).unwrap();
    for c in bare.captures_iter(&text) {
        push(String::new(), c[1].to_string());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vtt() {
        let t = "WEBVTT\n\n00:00:01.000 --> 00:00:03.500\nПривет <i>мир</i>\n\n00:00:04.000 --> 00:00:05.000\nПока";
        let c = parse(t);
        assert_eq!(c.len(), 2);
        assert_eq!(c[0].text, "Привет мир");
        assert!((c[0].end - 3.5).abs() < 1e-9);
    }

    #[test]
    fn srt() {
        let t = "1\n00:00:01,000 --> 00:00:02,000\nA\n\n2\n00:01:00,500 --> 00:01:02,000\nB\nC\n";
        let c = parse(t);
        assert_eq!(c.len(), 2);
        assert_eq!(c[1].text, "B\nC");
        assert!((c[1].start - 60.5).abs() < 1e-9);
    }

    #[test]
    fn ass() {
        let t = "[Script Info]\nTitle: x\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:01.00,0:00:02.50,Default,,0,0,0,,{\\an8}Hello, world\\Nline2\n";
        let c = parse(t);
        assert_eq!(c.len(), 1);
        assert_eq!(c[0].text, "Hello, world\nline2");
        assert!((c[0].end - 2.5).abs() < 1e-9);
    }

    #[test]
    fn text_lookup() {
        let tr = SubtitleTrack { label: "x".into(), cues: parse("WEBVTT\n\n00:00:01.000 --> 00:00:03.000\nA\n\n00:00:05.000 --> 00:00:06.000\nB") };
        assert_eq!(tr.text_at(0.5), None);
        assert_eq!(tr.text_at(2.0).as_deref(), Some("A"));
        assert_eq!(tr.text_at(4.0), None);
        assert_eq!(tr.text_at(5.5).as_deref(), Some("B"));
    }

    #[test]
    fn finds_tracks() {
        let html = r#"<track kind="subtitles" src="/s/ru.vtt" label="Русский"> {"subtitle":"[EN]https://x/en.srt"}"#;
        let t = find_tracks(html, "https://p.example/page");
        assert_eq!(t.len(), 2);
        assert_eq!(t[0].url, "https://p.example/s/ru.vtt");
        assert_eq!(t[0].label, "Русский");
        assert_eq!(t[1].label, "EN");
    }
}

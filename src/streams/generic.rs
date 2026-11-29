//! Универсальные адаптеры: прямые MP4/HLS и разбор произвольной iframe-страницы.

use super::{browser_headers, Headers, Resolved, SourceAdapter, Stream, StreamKind};
use crate::subtitles;
use crate::util::{absolutize, get_text, https_upgrade, AniError, Result, BROWSER_UA};
use async_trait::async_trait;
use regex::Regex;

pub struct DirectAdapter;
pub struct IframeAdapter;

#[async_trait]
impl SourceAdapter for DirectAdapter {
    fn name(&self) -> &'static str {
        "Direct"
    }
    fn matches(&self, target: &str) -> bool {
        matches!(StreamKind::detect(target), StreamKind::Mp4 | StreamKind::Hls | StreamKind::Dash)
    }
    async fn resolve(&self, target: &str) -> Result<Resolved> {
        let url = https_upgrade(target);
        let referer = url::Url::parse(&url).map(|u| format!("{}://{}/", u.scheme(), u.host_str().unwrap_or_default())).unwrap_or_default();
        let mut h = Headers::new();
        h.insert("User-Agent".into(), BROWSER_UA.into());
        if !referer.is_empty() {
            h.insert("Referer".into(), referer);
        }
        Ok(Resolved { streams: vec![Stream::new(url, "720", h)], ..Default::default() })
    }
}

/// Ищет в тексте HLS/MP4-ссылки. Форматы:
/// 1) `[1080p]https://….m3u8` (PlayerJS), 2) `"file":"…"`, 3) любые `.m3u8`/`.mp4`.
pub fn extract_streams(text: &str, base: &str, headers: &Headers) -> Vec<Stream> {
    let text = text.replace("\\/", "/").replace("\\u0026", "&");
    let mut out: Vec<Stream> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut push = |url: String, q: String, out: &mut Vec<Stream>| {
        let abs = absolutize(&url, base);
        if seen.insert(abs.clone()) {
            out.push(Stream::new(abs, q, headers.clone()));
        }
    };

    let tagged = Regex::new(r#"\[(\d{3,4})p?\]\s*((?:https?:)?//[^\s"'<>\\,\[\]]+?\.(?:m3u8|mp4)[^\s"'<>\\,\[\]]*)"#).unwrap();
    for c in tagged.captures_iter(&text) {
        push(c[2].to_string(), c[1].to_string(), &mut out);
    }
    if out.is_empty() {
        let bare = Regex::new(r#"((?:https?:)?//[^"'\s<>\\]+?\.(?:m3u8|mp4)[^"'\s<>\\]*)"#).unwrap();
        for c in bare.captures_iter(&text) {
            let url = c[1].to_string();
            let q = Regex::new(r"(\d{3,4})p?[./_]").unwrap().captures(&url).map(|m| m[1].to_string()).unwrap_or_else(|| "720".into());
            push(url, q, &mut out);
        }
    }
    super::sort_by_quality(&mut out);
    out
}

#[async_trait]
impl SourceAdapter for IframeAdapter {
    fn name(&self) -> &'static str {
        "Iframe"
    }
    fn matches(&self, target: &str) -> bool {
        target.starts_with("http") || target.starts_with("//")
    }
    async fn resolve(&self, target: &str) -> Result<Resolved> {
        let url = https_upgrade(target);
        let parsed = url::Url::parse(&url).map_err(|e| AniError::Parse(e.to_string()))?;
        let referer = format!("{}://{}/", parsed.scheme(), parsed.host_str().unwrap_or_default());
        let headers = browser_headers(&referer);
        let (status, html) =
            get_text(&url, &[("Accept", "text/html,application/xhtml+xml,*/*"), ("User-Agent", BROWSER_UA), ("Referer", &referer)]).await?;
        let streams = extract_streams(&html, &url, &headers);
        let subs = subtitles::find_tracks(&html, &url);
        if streams.is_empty() {
            return Err(AniError::NotFound(format!("на странице нет ссылок на видео (HTTP {status}, {} байт)", html.len())));
        }
        Ok(Resolved { streams, subtitles: subs, detail: format!("iframe → HTTP {status}\n"), ..Default::default() })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tagged_playerjs_links() {
        let t = r#"file:"[480p]https://a.b/480.m3u8,[1080p]https://a.b/1080.m3u8""#;
        let s = extract_streams(t, "https://a.b/", &Headers::new());
        assert_eq!(s.len(), 2);
        assert_eq!(s[0].quality, "1080");
        assert_eq!(s[0].kind, StreamKind::Hls);
    }

    #[test]
    fn bare_links_and_protocol_relative() {
        let t = r#"<video src="//cdn.x/video/720p.mp4"></video>"#;
        let s = extract_streams(t, "https://x/", &Headers::new());
        assert_eq!(s.len(), 1);
        assert_eq!(s[0].url, "https://cdn.x/video/720p.mp4");
        assert_eq!(s[0].quality, "720");
    }
}

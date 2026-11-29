//! Расширяемая система определения видеопотоков.
//!
//! Каждый источник — адаптер `SourceAdapter`. `Registry` перебирает адаптеры по порядку
//! и возвращает первый успешный результат. Результат содержит потоки с их качеством и
//! заголовками (Referer / User-Agent), внешние субтитры и метки OP/ED, если источник их отдаёт.

pub mod generic;
pub mod kodik;
pub mod libria;
pub mod sibnet;

use crate::subtitles::SubtitleRef;
use crate::util::{AniError, Result};
use async_trait::async_trait;
use std::collections::BTreeMap;

pub type Headers = BTreeMap<String, String>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StreamKind {
    Mp4,
    Hls,
    Dash,
    Unknown,
}

impl StreamKind {
    pub fn detect(url: &str) -> StreamKind {
        let path = url.split(['?', '#']).next().unwrap_or(url).to_lowercase();
        if path.ends_with(".m3u8") || path.contains(".m3u8") || path.ends_with("manifest.m3u8") {
            StreamKind::Hls
        } else if path.ends_with(".mpd") {
            StreamKind::Dash
        } else if path.ends_with(".mp4") || path.ends_with(".m4v") || path.ends_with(".webm") {
            StreamKind::Mp4
        } else {
            StreamKind::Unknown
        }
    }
}

#[derive(Clone, Debug)]
pub struct Stream {
    pub url: String,
    /// Высота кадра в пикселях в виде строки: "480", "720", "1080".
    pub quality: String,
    pub kind: StreamKind,
    pub headers: Headers,
}

impl Stream {
    pub fn new(url: impl Into<String>, quality: impl Into<String>, headers: Headers) -> Stream {
        let url = crate::util::https_upgrade(&url.into());
        let kind = StreamKind::detect(&url);
        Stream { url, quality: quality.into(), kind, headers }
    }
}

#[derive(Clone, Debug, Default)]
pub struct Markers {
    pub opening: Option<(f64, f64)>,
    pub ending: Option<(f64, f64)>,
    pub recap: Option<(f64, f64)>,
}

impl Markers {
    pub fn is_empty(&self) -> bool {
        self.opening.is_none() && self.ending.is_none() && self.recap.is_none()
    }
    /// Объединение: значения `self` важнее.
    pub fn merged(self, other: Markers) -> Markers {
        Markers {
            opening: self.opening.or(other.opening),
            ending: self.ending.or(other.ending),
            recap: self.recap.or(other.recap),
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct Resolved {
    pub adapter: String,
    pub streams: Vec<Stream>,
    pub subtitles: Vec<SubtitleRef>,
    pub markers: Markers,
    /// Диагностика для отчёта об ошибке.
    pub detail: String,
}

#[async_trait]
pub trait SourceAdapter: Send + Sync {
    fn name(&self) -> &'static str;
    fn matches(&self, target: &str) -> bool;
    async fn resolve(&self, target: &str) -> Result<Resolved>;
}

pub struct Registry {
    adapters: Vec<Box<dyn SourceAdapter>>,
}

impl Registry {
    pub fn standard() -> Registry {
        Registry {
            adapters: vec![
                Box::new(libria::LibriaAdapter),
                Box::new(sibnet::SibnetAdapter),
                Box::new(kodik::KodikAdapter),
                Box::new(generic::DirectAdapter),
                Box::new(generic::IframeAdapter),
            ],
        }
    }

    pub fn register(&mut self, adapter: Box<dyn SourceAdapter>) {
        self.adapters.insert(0, adapter);
    }

    pub async fn resolve(&self, target: &str) -> Result<Resolved> {
        let mut detail = String::new();
        for adapter in self.adapters.iter().filter(|a| a.matches(target)) {
            match adapter.resolve(target).await {
                Ok(mut r) if !r.streams.is_empty() => {
                    r.adapter = adapter.name().into();
                    r.detail = format!("{detail}{}", r.detail);
                    return Ok(r);
                }
                Ok(r) => detail.push_str(&format!("{}: пустой результат. {}\n", adapter.name(), r.detail)),
                Err(e) => detail.push_str(&format!("{}: {e}\n", adapter.name())),
            }
        }
        Err(AniError::NotFound(format!("не удалось получить поток.\n{detail}")))
    }
}

/// Выбор потока по предпочитаемому качеству: ближайшее не выше предпочитаемого, иначе минимальное выше.
pub fn pick_quality<'a>(streams: &'a [Stream], preferred: &str) -> Option<&'a Stream> {
    let want: i64 = preferred.trim_end_matches('p').parse().unwrap_or(1080);
    let q = |s: &Stream| s.quality.trim_end_matches('p').parse::<i64>().unwrap_or(0);
    streams
        .iter()
        .filter(|s| q(s) <= want)
        .max_by_key(|s| q(s))
        .or_else(|| streams.iter().min_by_key(|s| q(s)))
}

pub fn sort_by_quality(streams: &mut [Stream]) {
    streams.sort_by_key(|s| std::cmp::Reverse(s.quality.trim_end_matches('p').parse::<i64>().unwrap_or(0)));
}

pub fn browser_headers(referer: &str) -> Headers {
    let mut h = Headers::new();
    h.insert("User-Agent".into(), crate::util::BROWSER_UA.into());
    h.insert("Referer".into(), referer.into());
    h
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(q: &str) -> Stream {
        Stream::new(format!("https://x/{q}.mp4"), q, Headers::new())
    }

    #[test]
    fn detects_kinds() {
        assert_eq!(StreamKind::detect("https://a/b/index.m3u8?x=1"), StreamKind::Hls);
        assert_eq!(StreamKind::detect("https://a/b/video.mp4"), StreamKind::Mp4);
        assert_eq!(StreamKind::detect("https://a/b/video.mpd"), StreamKind::Dash);
        assert_eq!(StreamKind::detect("https://a/b/video"), StreamKind::Unknown);
    }

    #[test]
    fn picks_quality() {
        let v = vec![s("480"), s("720"), s("1080")];
        assert_eq!(pick_quality(&v, "720").unwrap().quality, "720");
        assert_eq!(pick_quality(&v, "1080").unwrap().quality, "1080");
        assert_eq!(pick_quality(&v, "360").unwrap().quality, "480");
        assert_eq!(pick_quality(&v, "2160").unwrap().quality, "1080");
    }
}

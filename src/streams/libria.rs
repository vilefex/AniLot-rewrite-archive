//! AniLibria / AniLiberty. Старый api.anilibria.tv/v2 отключён (HTTP 410), поэтому потоки
//! берутся из нового API v1; iframe-ссылки `libria.fun` разбираются общим адаптером.

use super::{Headers, Markers, Resolved, SourceAdapter, Stream};
use crate::util::{first_match, http, AniError, Result};
use async_trait::async_trait;
use serde_json::Value;

pub struct LibriaAdapter;

const BASES: [&str; 2] = ["https://aniliberty.top/api/v1", "https://anilibria.top/api/v1"];

pub fn quality_from_key(key: &str) -> String {
    match key.to_lowercase().as_str() {
        "fhd" => "1080".into(),
        "hd" => "720".into(),
        "sd" => "480".into(),
        other => other.to_string(),
    }
}

fn marker(episode: &Value, name: &str) -> Option<(f64, f64)> {
    let m = episode.get(name)?;
    let start = m.get("start")?.as_f64()?;
    let stop = m.get("stop")?.as_f64()?;
    (stop > start).then_some((start, stop))
}

/// Выбор серии по `ordinal`, иначе по индексу.
pub fn choose_episode(episodes: &[Value], number: f64) -> Option<&Value> {
    episodes
        .iter()
        .find(|e| e.get("ordinal").and_then(|o| o.as_f64()) == Some(number))
        .or_else(|| {
            let idx = number as i64 - 1;
            (idx >= 0).then(|| episodes.get(idx as usize)).flatten()
        })
}

#[async_trait]
impl SourceAdapter for LibriaAdapter {
    fn name(&self) -> &'static str {
        "Libria"
    }

    fn matches(&self, target: &str) -> bool {
        let l = target.to_lowercase();
        (l.contains("libria") || l.contains("libert")) && !l.contains("iframe.php")
    }

    async fn resolve(&self, target: &str) -> Result<Resolved> {
        let key = first_match(r"[?&]id=(\d+)", target)
            .or_else(|| first_match(r"/release/([a-z0-9_-]+)", target))
            .ok_or_else(|| AniError::Parse("не удалось определить релиз из ссылки".into()))?;
        let number: f64 = first_match(r"[?&]ep=(\d+)", target).and_then(|s| s.parse().ok()).unwrap_or(1.0);
        let mut detail = String::new();
        let mut release: Option<Value> = None;
        for base in BASES {
            let url = format!("{base}/anime/releases/{key}");
            match http().get(&url).header("Accept", "application/json").send().await {
                Ok(resp) => {
                    let status = resp.status();
                    detail.push_str(&format!("{base} → HTTP {status}\n"));
                    if status.is_success() {
                        if let Ok(v) = resp.json::<Value>().await {
                            release = Some(v);
                            break;
                        }
                    }
                }
                Err(e) => detail.push_str(&format!("{base} → {e}\n")),
            }
        }
        let release = release.ok_or_else(|| AniError::Network(format!("AniLiberty недоступен\n{detail}")))?;
        let episodes = release.get("episodes").and_then(|e| e.as_array()).cloned().unwrap_or_default();
        let chosen = choose_episode(&episodes, number).ok_or_else(|| AniError::NotFound(format!("серия {number}")))?;

        let mut markers = Markers::default();
        markers.opening = marker(chosen, "opening");
        markers.ending = marker(chosen, "ending");

        let mut streams = Vec::new();
        for k in ["hls_480", "hls_720", "hls_1080"] {
            let Some(link) = chosen.get(k).and_then(|l| l.as_str()).filter(|l| !l.is_empty()) else { continue };
            let link = if link.starts_with('/') { format!("https://aniliberty.top{link}") } else { link.to_string() };
            streams.push(Stream::new(link, quality_from_key(&k[4..]), Headers::new()));
        }
        Ok(Resolved { streams, markers, detail, ..Default::default() })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn quality_keys() {
        assert_eq!(quality_from_key("fhd"), "1080");
        assert_eq!(quality_from_key("1080"), "1080");
    }

    #[test]
    fn episode_choice() {
        let eps = vec![json!({"ordinal": 1.0}), json!({"ordinal": 2.0}), json!({"ordinal": 5.0})];
        assert_eq!(choose_episode(&eps, 5.0).unwrap()["ordinal"], 5.0);
        // нет ordinal=3 → берём по индексу
        assert_eq!(choose_episode(&eps, 3.0).unwrap()["ordinal"], 5.0);
        assert!(choose_episode(&eps, 9.0).is_none());
    }
}

//! AniSkip: сопоставление релиза Anixart с MAL ID (через Shikimori), получение меток OP/ED/Recap,
//! кэширование (в том числе отрицательного результата) и логика автоматического пропуска.

use crate::anixart::Release;
use crate::shikimori::{client as shiki, matching::choose_candidate};
use crate::storage::store;
use crate::streams::Markers;
use crate::util::{http, now_secs, AniError, Result};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::time::Duration;

const MAL_IDS_NS: &str = "aniskip_mal_ids_v1";
const MAL_MISS_NS: &str = "aniskip_mal_miss_v1";
const MARKERS_NS: &str = "aniskip_markers_v1";
pub const MAL_MISS_TTL: u64 = 7 * 24 * 3600;
pub const MARKERS_TTL: u64 = 14 * 24 * 3600;
pub const MARKERS_MISS_TTL: u64 = 24 * 3600;
pub const MARKERS_PRUNE_AGE: u64 = 60 * 24 * 3600;
pub const MARKERS_MAX_ENTRIES: usize = 300;

#[derive(Serialize, Deserialize, Default, Clone)]
struct CacheEntry {
    time: u64,
    opening: Option<(f64, f64)>,
    ending: Option<(f64, f64)>,
    recap: Option<(f64, f64)>,
}

impl CacheEntry {
    fn markers(&self) -> Markers {
        Markers { opening: self.opening, ending: self.ending, recap: self.recap }
    }
}

/// Разбор ответа `skip-times`: чистые op/ed важнее mixed-op/mixed-ed.
pub fn parse_response(json: &Value) -> Markers {
    let mut primary = Markers::default();
    let mut mixed = Markers::default();
    let Some(results) = json.get("results").and_then(|r| r.as_array()) else { return Markers::default() };
    for item in results {
        let Some(interval) = item.get("interval") else { continue };
        let start = interval.get("startTime").and_then(|v| v.as_f64()).unwrap_or(0.0);
        let end = interval.get("endTime").and_then(|v| v.as_f64()).unwrap_or(0.0);
        if end <= start {
            continue;
        }
        let ty = item.get("skipType").and_then(|v| v.as_str()).unwrap_or("");
        let target = if ty.starts_with("mixed-") { &mut mixed } else { &mut primary };
        let slot = match ty {
            "op" | "mixed-op" => &mut target.opening,
            "ed" | "mixed-ed" => &mut target.ending,
            "recap" => &mut target.recap,
            _ => continue,
        };
        if slot.is_none() {
            *slot = Some((start, end));
        }
    }
    primary.merged(mixed)
}

/// Номер серии из названия. Первое попавшееся число НЕ берём: это может быть номер сезона
/// или часть названия.
pub fn episode_number_from_title(title: &str) -> Option<i64> {
    let t = title.trim();
    if t.is_empty() {
        return None;
    }
    if t.chars().all(|c| c.is_ascii_digit()) {
        return t.parse().ok();
    }
    let before = Regex::new(r"(?i)(\d{1,4})\s*[-–]?\s*(?:сер\w*|эп\w*|ep\w*|episode)").unwrap();
    let after = Regex::new(r"(?i)(?:сер\w*|эп\w*|ep\w*|episode)\s*[#№.:-]?\s*(\d{1,4})").unwrap();
    before.captures(t).or_else(|| after.captures(t)).and_then(|c| c[1].parse().ok())
}

async fn get_with_retry(url: &str, tries: u32) -> Result<(u16, Option<Value>)> {
    let mut code = 0u16;
    for i in 0..tries {
        match http().get(url).header("User-Agent", "AniLot").timeout(Duration::from_secs(12)).send().await {
            Ok(resp) => {
                code = resp.status().as_u16();
                if code == 200 {
                    return Ok((code, resp.json::<Value>().await.ok()));
                }
                if code == 404 || ((400..500).contains(&code) && code != 429) {
                    break;
                }
            }
            Err(e) if i + 1 == tries => return Err(e.into()),
            Err(_) => {}
        }
        tokio::time::sleep(Duration::from_millis(800 * (i as u64 + 1))).await;
    }
    Ok((code, None))
}

fn prune(entries: Vec<(String, Value)>) {
    if entries.len() <= MARKERS_MAX_ENTRIES {
        return;
    }
    let now = now_secs();
    for (k, v) in entries {
        let t = v.get("time").and_then(|t| t.as_u64()).unwrap_or(0);
        if now.saturating_sub(t) > MARKERS_PRUNE_AGE {
            store().remove(MARKERS_NS, &k);
        }
    }
}

/// Метки для MAL ID и серии (с кэшем). Нет сети → устаревший кэш.
pub async fn fetch_markers(mal_id: i64, episode: i64) -> Option<Markers> {
    let key = format!("{mal_id}-{episode}");
    let cached: Option<CacheEntry> = store().get(MARKERS_NS, &key);
    if let Some(c) = &cached {
        let m = c.markers();
        let ttl = if m.is_empty() { MARKERS_MISS_TTL } else { MARKERS_TTL };
        if now_secs().saturating_sub(c.time) < ttl {
            return (!m.is_empty()).then_some(m);
        }
    }
    let stale = cached.map(|c| c.markers()).filter(|m| !m.is_empty());
    let url = format!(
        "https://api.aniskip.com/v2/skip-times/{mal_id}/{episode}?types%5B%5D=op&types%5B%5D=ed&types%5B%5D=mixed-op&types%5B%5D=mixed-ed&types%5B%5D=recap&episodeLength=0"
    );
    let store_entry = |m: &Markers| {
        store().set(MARKERS_NS, &key, &CacheEntry { time: now_secs(), opening: m.opening, ending: m.ending, recap: m.recap });
        prune(store().entries(MARKERS_NS));
    };
    match get_with_retry(&url, 3).await {
        Ok((404, _)) => {
            store_entry(&Markers::default());
            None
        }
        Ok((200, Some(json))) => {
            if !json.get("found").and_then(|f| f.as_bool()).unwrap_or(false) {
                store_entry(&Markers::default());
                return None;
            }
            let m = parse_response(&json);
            store_entry(&m);
            (!m.is_empty()).then_some(m)
        }
        _ => stale,
    }
}

/// MAL ID релиза: кэш → поиск в Shikimori по оригинальному, затем русскому названию.
pub async fn resolve_mal_id(release: &Release) -> Option<i64> {
    let key = release.id.to_string();
    if let Some(id) = store().get::<i64>(MAL_IDS_NS, &key) {
        return Some(id);
    }
    if let Some(t) = store().get::<u64>(MAL_MISS_NS, &key) {
        if now_secs().saturating_sub(t) < MAL_MISS_TTL {
            return None;
        }
    }
    let mut any_ok = false;
    let mut queries: Vec<String> = Vec::new();
    for t in [&release.title_original, &release.title_ru] {
        if !t.is_empty() && !queries.contains(t) {
            queries.push(t.clone());
        }
    }
    for q in queries {
        match shiki::search_animes(&q, 8).await {
            Ok(cands) => {
                any_ok = true;
                if let Some(id) = choose_candidate(&cands, &q, release.year_num(), release.episodes_total) {
                    store().set(MAL_IDS_NS, &key, &id);
                    store().set("shikimori_rev", &key, &id);
                    return Some(id);
                }
            }
            Err(e) => log::warn!("[AniSkip] поиск в Shikimori не удался ({q}): {e}"),
        }
    }
    if any_ok {
        store().set(MAL_MISS_NS, &key, &now_secs()); // не нашли — не повторяем неделю
    }
    None
}

/// Полный путь: релиз + серия → метки.
pub async fn markers_for(release: &Release, position: i64, episode_title: &str) -> Result<Option<Markers>> {
    let episode = episode_number_from_title(episode_title).unwrap_or(position);
    if episode <= 0 {
        return Err(AniError::NotFound("номер серии недоступен".into()));
    }
    let Some(mal) = resolve_mal_id(release).await else { return Ok(None) };
    Ok(fetch_markers(mal, episode).await)
}

// ───────────── логика автопропуска ─────────────

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SkipKind {
    Opening,
    Ending,
    Recap,
}

impl SkipKind {
    pub fn label(self) -> &'static str {
        match self {
            SkipKind::Opening => "Пропустить опенинг",
            SkipKind::Ending => "Пропустить эндинг",
            SkipKind::Recap => "Пропустить рекап",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum SkipAction {
    None,
    /// Показать кнопку «Пропустить» (автопропуск выключен).
    Offer(SkipKind, f64),
    /// Выполнить переход немедленно.
    Auto(SkipKind, f64),
}

#[derive(Default)]
pub struct SkipController {
    markers: Markers,
    auto: bool,
    handled: Vec<SkipKind>,
}

impl SkipController {
    pub fn new(markers: Markers, auto: bool) -> Self {
        SkipController { markers, auto, handled: Vec::new() }
    }

    pub fn set_markers(&mut self, m: Markers) {
        self.markers = m;
        self.handled.clear();
    }

    pub fn set_auto(&mut self, auto: bool) {
        self.auto = auto;
    }

    pub fn has_markers(&self) -> bool {
        !self.markers.is_empty()
    }

    /// Вызывается при каждом обновлении позиции. Автопропуск срабатывает один раз на интервал,
    /// чтобы пользователь мог перемотать назад.
    pub fn on_tick(&mut self, pos: f64) -> SkipAction {
        let candidates = [
            (SkipKind::Opening, self.markers.opening),
            (SkipKind::Recap, self.markers.recap),
            (SkipKind::Ending, self.markers.ending),
        ];
        for (kind, range) in candidates {
            let Some((start, end)) = range else { continue };
            if pos + 0.25 >= start && pos < end - 0.5 {
                if self.auto && !self.handled.contains(&kind) {
                    self.handled.push(kind);
                    return SkipAction::Auto(kind, end);
                }
                return SkipAction::Offer(kind, end);
            }
        }
        SkipAction::None
    }

    pub fn on_seek_back(&mut self, pos: f64) {
        // После ручной перемотки назад в начало интервала автопропуск снова доступен.
        let m = &self.markers;
        let mut keep = Vec::new();
        for k in &self.handled {
            let r = match k {
                SkipKind::Opening => m.opening,
                SkipKind::Ending => m.ending,
                SkipKind::Recap => m.recap,
            };
            if r.map(|(s, _)| pos > s).unwrap_or(true) {
                keep.push(*k);
            }
        }
        self.handled = keep;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn primary_beats_mixed() {
        let j = json!({"found": true, "results": [
            {"skipType": "mixed-op", "interval": {"startTime": 10.0, "endTime": 90.0}},
            {"skipType": "op", "interval": {"startTime": 20.0, "endTime": 100.0}},
            {"skipType": "mixed-ed", "interval": {"startTime": 1300.0, "endTime": 1390.0}},
            {"skipType": "recap", "interval": {"startTime": 0.0, "endTime": 5.0}},
            {"skipType": "ed", "interval": {"startTime": 5.0, "endTime": 5.0}}
        ]});
        let m = parse_response(&j);
        assert_eq!(m.opening, Some((20.0, 100.0)));
        assert_eq!(m.ending, Some((1300.0, 1390.0)));
        assert_eq!(m.recap, Some((0.0, 5.0)));
    }

    #[test]
    fn episode_numbers() {
        assert_eq!(episode_number_from_title("5 серия"), Some(5));
        assert_eq!(episode_number_from_title("Серия 12"), Some(12));
        assert_eq!(episode_number_from_title("Episode 7"), Some(7));
        assert_eq!(episode_number_from_title("7"), Some(7));
        assert_eq!(episode_number_from_title("Сезон 2 финал"), None);
        assert_eq!(episode_number_from_title(""), None);
    }

    #[test]
    fn auto_skip_fires_once() {
        let m = Markers { opening: Some((10.0, 90.0)), ending: None, recap: None };
        let mut c = SkipController::new(m, true);
        assert_eq!(c.on_tick(5.0), SkipAction::None);
        assert_eq!(c.on_tick(10.0), SkipAction::Auto(SkipKind::Opening, 90.0));
        // пользователь вернулся назад внутрь интервала — теперь предлагаем кнопку, но не прыгаем
        assert_eq!(c.on_tick(20.0), SkipAction::Offer(SkipKind::Opening, 90.0));
        assert_eq!(c.on_tick(95.0), SkipAction::None);
    }

    #[test]
    fn offer_when_auto_disabled() {
        let m = Markers { opening: None, ending: Some((1300.0, 1390.0)), recap: None };
        let mut c = SkipController::new(m, false);
        assert_eq!(c.on_tick(1301.0), SkipAction::Offer(SkipKind::Ending, 1390.0));
    }

    #[test]
    fn seek_back_rearms_auto() {
        let m = Markers { opening: Some((10.0, 90.0)), ending: None, recap: None };
        let mut c = SkipController::new(m, true);
        assert!(matches!(c.on_tick(11.0), SkipAction::Auto(..)));
        c.on_seek_back(5.0);
        assert!(matches!(c.on_tick(11.0), SkipAction::Auto(..)));
    }
}

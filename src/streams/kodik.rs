//! Kodik и Aniqit (общий движок плеера).
//!
//! Схема: страница iframe → `urlParams` + `videoInfo.{type,hash,id}` → скрипт плеера,
//! в котором Base64 хранит путь POST-эндпоинта → POST с параметрами → ссылки качества,
//! закодированные ROT-N + Base64. Поставщик может менять схему в любой момент — адаптер
//! при неудаче возвращает диагностику, а остальные адаптеры остаются доступны.

use super::{Headers, Resolved, SourceAdapter, Stream};
use crate::util::{first_match, get_text, http, AniError, Result, BROWSER_UA};
use async_trait::async_trait;
use base64::Engine;
use serde_json::Value;

pub struct KodikAdapter;

pub fn is_kodik_like(target: &str) -> bool {
    let l = target.to_lowercase();
    ["kodik.", "aniqit.", "kodikplayer.", "kodikapi."].iter().any(|h| l.contains(h))
}

fn rot(s: &str, shift: u8) -> String {
    s.chars()
        .map(|c| match c {
            'a'..='z' => (((c as u8 - b'a' + shift) % 26) + b'a') as char,
            'A'..='Z' => (((c as u8 - b'A' + shift) % 26) + b'A') as char,
            other => other,
        })
        .collect()
}

fn b64_decode(s: &str) -> Option<Vec<u8>> {
    let mut t: String = s.trim().replace('-', "+").replace('_', "/");
    while t.len() % 4 != 0 {
        t.push('=');
    }
    base64::engine::general_purpose::STANDARD.decode(t.as_bytes()).ok()
}

/// Подбирает сдвиг ROT так, чтобы после Base64 получился URL.
pub fn decode_src(src: &str) -> Option<String> {
    if src.starts_with("http") || src.starts_with("//") {
        return Some(src.to_string());
    }
    for shift in 0..26u8 {
        let Some(bytes) = b64_decode(&rot(src, shift)) else { continue };
        let Ok(text) = String::from_utf8(bytes) else { continue };
        if text.starts_with("http") || text.starts_with("//") {
            return Some(text);
        }
    }
    None
}

/// Для каждого качества Kodik отдаёт ссылку на `.../720.mp4:hls:manifest.m3u8`.
pub fn normalize_link(link: &str) -> String {
    let l = if let Some(rest) = link.strip_prefix("//") { format!("https://{rest}") } else { link.to_string() };
    l
}

#[async_trait]
impl SourceAdapter for KodikAdapter {
    fn name(&self) -> &'static str {
        "Kodik/Aniqit"
    }

    fn matches(&self, target: &str) -> bool {
        is_kodik_like(target)
    }

    async fn resolve(&self, target: &str) -> Result<Resolved> {
        let link = crate::util::https_upgrade(target);
        let parsed = url::Url::parse(&link).map_err(|e| AniError::Parse(e.to_string()))?;
        let origin = format!("{}://{}", parsed.scheme(), parsed.host_str().unwrap_or_default());
        let mut detail = format!("Kodik: {link}\n");

        // Подписанная ссылка Anixart (`?d=…&s=…&ip=…`) привязана к IP и может давать HTTP 500 —
        // тогда повторяем запрос по адресу без параметров (страница плеера отдаётся и так).
        let mut page = String::new();
        let mut page_url = link.clone();
        let mut candidates = vec![link.clone()];
        let bare = link.split('?').next().unwrap_or(&link).to_string();
        if bare != link {
            candidates.push(bare);
        }
        let mut found_params = None;
        for cand in &candidates {
            // Referer НЕ отправляем: с чужим Referer плеер подписывает параметры для другого домена и ftor отвечает 500.
            let (status, text) = get_text(cand, &[("User-Agent", BROWSER_UA)]).await?;
            detail.push_str(&format!("iframe {} → HTTP {status}\n", if cand == &link { "(signed)" } else { "(bare)" }));
            if let Some(p) = first_match(r"urlParams\s*=\s*'(\{.*?\})'", &text).or_else(|| first_match(r"urlParams\s*=\s*(\{.*?\})\s*;", &text)) {
                found_params = Some(p);
                page = text;
                page_url = cand.clone();
                break;
            }
        }
        let url_params = found_params.ok_or_else(|| AniError::Parse("в iframe нет urlParams".into()))?;
        let params: Value = serde_json::from_str(&url_params)?;
        // Поставщик переименовывал переменную: videoInfo → vInfo.
        let var = |name: &str| first_match(&format!(r#"(?:videoInfo|vInfo)\.{name}\s*=\s*['"]([^'"]+)['"]"#), &page);
        let ty = var("type").ok_or_else(|| AniError::Parse("нет vInfo.type".into()))?;
        let hash = var("hash").ok_or_else(|| AniError::Parse("нет vInfo.hash".into()))?;
        let id = var("id").ok_or_else(|| AniError::Parse("нет vInfo.id".into()))?;

        let script_path = first_match(r#"<script[^>]+src="(/assets/js/app\.player_[^"]+\.js)""#, &page)
            .ok_or_else(|| AniError::Parse("не найден скрипт плеера".into()))?;
        let (_, js) = get_text(&format!("{origin}{script_path}"), &[("User-Agent", BROWSER_UA), ("Referer", &page_url)]).await?;
        let enc_path = first_match(r#"url:\s*atob\("([A-Za-z0-9+/=]+)"\)"#, &js)
            .or_else(|| first_match(r#"atob\("([A-Za-z0-9+/=]{8,})"\)"#, &js))
            .ok_or_else(|| AniError::Parse("в скрипте не найден путь эндпоинта".into()))?;
        let post_path = String::from_utf8(b64_decode(&enc_path).ok_or_else(|| AniError::Parse("Base64 пути".into()))?)
            .map_err(|e| AniError::Parse(e.to_string()))?;

        let g = |k: &str| params.get(k).map(|v| v.as_str().map(|s| s.to_string()).unwrap_or_else(|| v.to_string())).unwrap_or_default();
        let form = vec![
            ("d", g("d")),
            ("d_sign", g("d_sign")),
            ("pd", g("pd")),
            ("pd_sign", g("pd_sign")),
            ("ref", g("ref")),
            ("ref_sign", g("ref_sign")),
            ("bad_user", "true".to_string()),
            ("cdn_is_working", "true".to_string()),
            ("type", ty),
            ("hash", hash),
            ("id", id),
            ("info", "{}".to_string()),
        ];
        let resp = http()
            .post(format!("{origin}{post_path}"))
            .header("User-Agent", BROWSER_UA)
            .header("Referer", &page_url)
            .header("Origin", &origin)
            .header("X-Requested-With", "XMLHttpRequest")
            .form(&form)
            .send()
            .await?;
        let status = resp.status();
        detail.push_str(&format!("{post_path} → HTTP {status}\n"));
        if !status.is_success() {
            return Err(AniError::Http(status.as_u16()));
        }
        let data: Value = resp.json().await?;
        let links = data.get("links").and_then(|l| l.as_object()).ok_or_else(|| AniError::Parse("в ответе нет links".into()))?;

        let mut headers = Headers::new();
        headers.insert("User-Agent".into(), BROWSER_UA.into());
        headers.insert("Referer".into(), format!("{origin}/"));
        let mut streams = Vec::new();
        for (quality, variants) in links {
            let Some(src) = variants.get(0).and_then(|v| v.get("src")).and_then(|s| s.as_str()) else { continue };
            if let Some(decoded) = decode_src(src) {
                streams.push(Stream::new(normalize_link(&decoded), quality.clone(), headers.clone()));
            }
        }
        super::sort_by_quality(&mut streams);
        Ok(Resolved { streams, detail, ..Default::default() })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_rot_base64() {
        // "https://cdn.example/720.mp4:hls:manifest.m3u8" → base64 → ROT13
        let plain = "https://cdn.example/720.mp4:hls:manifest.m3u8";
        let b64 = base64::engine::general_purpose::STANDARD.encode(plain);
        let encoded = rot(&b64, 13);
        assert_eq!(decode_src(&encoded).as_deref(), Some(plain));
    }

    #[test]
    fn passes_plain_links() {
        assert_eq!(decode_src("//cdn/x.m3u8").as_deref(), Some("//cdn/x.m3u8"));
        assert_eq!(normalize_link("//cdn/x.m3u8"), "https://cdn/x.m3u8");
    }

    #[test]
    fn matches_hosts() {
        assert!(is_kodik_like("https://kodik.info/seria/1/hash/720p"));
        assert!(is_kodik_like("//aniqit.com/seria/1"));
        assert!(!is_kodik_like("https://video.sibnet.ru/x"));
    }
}

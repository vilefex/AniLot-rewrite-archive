//! Sibnet. Страница плеера (`shell.php`) отдаёт путь `/v/<hash>/<id>.mp4`, который редиректит
//! на CDN и требует Referer. Редирект НЕ разворачиваем: CDN-адрес содержит короткоживущую
//! подпись, поэтому плеер получает стабильную ссылку и проходит редирект сам (с теми же заголовками).

use super::{Headers, Resolved, SourceAdapter, Stream};
use crate::subtitles;
use crate::util::{absolutize, first_match, get_text, https_upgrade, AniError, Result, BROWSER_UA};
use async_trait::async_trait;

pub struct SibnetAdapter;

const HOME: &str = "https://video.sibnet.ru/";

pub fn extract_video_id(target: &str) -> Option<String> {
    first_match(r"videoid=(\d+)", target)
        .or_else(|| first_match(r"/video(\d+)", target))
        .or_else(|| first_match(r"embed/(\d+)", target))
        .or_else(|| first_match(r"[?&]id=(\d+)", target))
}

pub fn extract_direct(text: &str) -> Option<String> {
    first_match(r#"((?:https?:)?//[^"'\s<>]+?/v/[^"'\s<>]+?\.mp4(?:\?[^"'\s<>]*)?)"#, text)
        .or_else(|| first_match(r#"(/v/[^"'\s<>]+?\.mp4(?:\?[^"'\s<>]*)?)"#, text))
}

pub fn extract_media(html: &str) -> Option<String> {
    first_match(r#"((?:https?:)?//[^"'\s<>]+?\.mp4(?:\?[^"'\s<>]*)?)"#, html)
        .or_else(|| first_match(r#"(/v/[^"'\s<>]+?\.mp4(?:\?[^"'\s<>]*)?)"#, html))
}

#[async_trait]
impl SourceAdapter for SibnetAdapter {
    fn name(&self) -> &'static str {
        "Sibnet"
    }

    fn matches(&self, target: &str) -> bool {
        target.to_lowercase().contains("sibnet")
    }

    async fn resolve(&self, target: &str) -> Result<Resolved> {
        let mut detail = format!("Sibnet: {target}\n");
        let mut subs = Vec::new();
        let (media, shell) = if let Some(direct) = extract_direct(target) {
            (absolutize(&direct, HOME), HOME.to_string())
        } else {
            let id = extract_video_id(target)
                .ok_or_else(|| AniError::Parse("не удалось определить videoid, прямой /v/…mp4 в ссылке нет".into()))?;
            let shell = format!("https://video.sibnet.ru/shell.php?videoid={id}");
            let with_ua = [("User-Agent", BROWSER_UA), ("Referer", HOME), ("Accept", "text/html,application/xhtml+xml,*/*")];
            let (status, mut html) = get_text(&shell, &with_ua).await?;
            detail.push_str(&format!("shell.php → HTTP {status}\n"));
            if html.trim().is_empty() {
                // Некоторые ответы Sibnet зависят от заголовков клиента — повторяем без User-Agent.
                let (status, h) = get_text(&shell, &[("Referer", HOME)]).await?;
                detail.push_str(&format!("shell.php (retry) → HTTP {status}\n"));
                html = h;
            }
            if html.trim().is_empty() {
                return Err(AniError::NotFound("Sibnet вернул пустую страницу shell.php".into()));
            }
            let html = html.replace("\\/", "/");
            subs = subtitles::find_tracks(&html, &shell);
            let media = extract_media(&html).ok_or_else(|| AniError::NotFound("в shell.php не найдена MP4-ссылка".into()))?;
            (absolutize(&media, &shell), shell)
        };

        let stable = https_upgrade(&media);
        if !stable.starts_with("https://") {
            return Err(AniError::Parse(format!("некорректная MP4-ссылка: {media}")));
        }
        let mut headers = Headers::new();
        headers.insert("User-Agent".into(), BROWSER_UA.into());
        headers.insert("Referer".into(), shell);
        detail.push_str("используется стабильная ссылка Sibnet\n");
        Ok(Resolved { streams: vec![Stream::new(stable, "720", headers)], subtitles: subs, detail, ..Default::default() })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids() {
        assert_eq!(extract_video_id("https://video.sibnet.ru/shell.php?videoid=123"), Some("123".into()));
        assert_eq!(extract_video_id("https://video.sibnet.ru/video456-name/"), Some("456".into()));
        assert_eq!(extract_video_id("https://video.sibnet.ru/nothing"), None);
    }

    #[test]
    fn direct_and_media() {
        assert_eq!(
            extract_direct("https://video.sibnet.ru/v/abcd/1.mp4?x=1"),
            Some("https://video.sibnet.ru/v/abcd/1.mp4?x=1".into())
        );
        let html = r#"player.src([{src: "/v/hash/55.mp4", type: "video/mp4"}])"#;
        assert_eq!(extract_media(html), Some("/v/hash/55.mp4".into()));
    }
}

//! Внешние плееры (VLC, Outplayer, nPlayer), «поделиться ссылкой» и открытие страниц в браузере.

use crate::settings::PlayerKind;
use crate::streams::Stream;
use crate::util::{AniError, Result};

fn enc(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes()).collect()
}

/// URL-схема внешнего плеера для мобильных платформ.
pub fn scheme_url(kind: PlayerKind, url: &str, ios: bool) -> Option<String> {
    match kind {
        PlayerKind::Internal => None,
        PlayerKind::Vlc => Some(if ios { format!("vlc-x-callback://x-callback-url/stream?url={}", enc(url)) } else { format!("vlc://{url}") }),
        PlayerKind::Outplayer => Some(format!("outplayer://{url}")),
        PlayerKind::Nplayer => Some(format!("nplayer-{url}")),
    }
}

pub fn open_url(url: &str) -> Result<()> {
    #[cfg(target_os = "android")]
    {
        return super::android::open_url(url);
    }
    #[cfg(target_os = "ios")]
    {
        return super::apple::open_url(url);
    }
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    {
        open::that(url).map_err(|e| AniError::Io(e.to_string()))
    }
}

/// Открыть поток во внешнем плеере.
pub fn open_in(kind: PlayerKind, stream: &Stream) -> Result<()> {
    #[cfg(any(target_os = "android", target_os = "ios"))]
    {
        let ios = cfg!(target_os = "ios");
        let link = scheme_url(kind, &stream.url, ios).ok_or_else(|| AniError::Unsupported("выбран встроенный плеер".into()))?;
        return open_url(&link);
    }
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    {
        // На десктопе внешний плеер запускается как процесс с теми же Referer / User-Agent.
        let program = match kind {
            PlayerKind::Vlc => "vlc",
            PlayerKind::Internal => return Err(AniError::Unsupported("выбран встроенный плеер".into())),
            _ => return Err(AniError::Unsupported("этот плеер доступен только на мобильных платформах".into())),
        };
        let mut cmd = std::process::Command::new(program);
        if let Some(r) = stream.headers.get("Referer") {
            cmd.arg(format!("--http-referrer={r}"));
        }
        if let Some(ua) = stream.headers.get("User-Agent") {
            cmd.arg(format!("--http-user-agent={ua}"));
        }
        cmd.arg(&stream.url).spawn().map(|_| ()).map_err(|e| AniError::Io(format!("не удалось запустить {program}: {e}")))
    }
}

/// «Поделиться»: на десктопе копирует ссылку в буфер обмена.
pub fn share_link(url: &str) -> Result<()> {
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    {
        let mut cb = arboard::Clipboard::new().map_err(|e| AniError::Io(e.to_string()))?;
        cb.set_text(url.to_string()).map_err(|e| AniError::Io(e.to_string()))
    }
    #[cfg(any(target_os = "android", target_os = "ios"))]
    {
        // Системное меню «Поделиться» на мобильных открывается мостом платформы; здесь —
        // безопасный запасной вариант: передать ссылку системе как обычный URL.
        open_url(url)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schemes() {
        assert_eq!(scheme_url(PlayerKind::Vlc, "https://a/b.m3u8", false).unwrap(), "vlc://https://a/b.m3u8");
        assert!(scheme_url(PlayerKind::Vlc, "https://a/b", true).unwrap().starts_with("vlc-x-callback://"));
        assert_eq!(scheme_url(PlayerKind::Outplayer, "https://a", false).unwrap(), "outplayer://https://a");
        assert_eq!(scheme_url(PlayerKind::Nplayer, "https://a", false).unwrap(), "nplayer-https://a");
        assert!(scheme_url(PlayerKind::Internal, "x", false).is_none());
    }
}

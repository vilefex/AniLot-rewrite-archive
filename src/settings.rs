//! Настройки приложения (аналог AppSettingsDataController оригинала + новые параметры).

use crate::storage::store;
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use std::sync::OnceLock;

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub enum Theme {
    Light,
    Dark,
    System,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub enum DisplayStyle {
    Table,
    Cards,
}

/// Режим загрузки изображений.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImageMode {
    Auto,
    Direct,
    Proxy,
    Alternative,
}

impl ImageMode {
    pub const ALL: [ImageMode; 4] = [ImageMode::Auto, ImageMode::Direct, ImageMode::Proxy, ImageMode::Alternative];
    pub fn label(self) -> &'static str {
        match self {
            ImageMode::Auto => "Auto",
            ImageMode::Direct => "Direct",
            ImageMode::Proxy => "Proxy",
            ImageMode::Alternative => "Alternative",
        }
    }
    pub fn from_label(s: &str) -> ImageMode {
        Self::ALL.into_iter().find(|m| m.label().eq_ignore_ascii_case(s)).unwrap_or(ImageMode::Auto)
    }
}

/// Какой плеер использовать для просмотра.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub enum PlayerKind {
    Internal,
    Vlc,
    Outplayer,
    Nplayer,
}

impl PlayerKind {
    pub const ALL: [PlayerKind; 4] = [PlayerKind::Internal, PlayerKind::Vlc, PlayerKind::Outplayer, PlayerKind::Nplayer];
    pub fn label(self) -> &'static str {
        match self {
            PlayerKind::Internal => "Встроенный",
            PlayerKind::Vlc => "VLC",
            PlayerKind::Outplayer => "Outplayer",
            PlayerKind::Nplayer => "nPlayer",
        }
    }
    pub fn from_label(s: &str) -> PlayerKind {
        Self::ALL.into_iter().find(|m| m.label() == s).unwrap_or(PlayerKind::Internal)
    }
}

/// Способ подключения к API Anixart.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub enum ApiConnection {
    Auto,
    Primary,
    Alternative,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(default)]
pub struct Settings {
    // внешний вид
    pub theme: Theme,
    pub accent_color: String,
    pub display_style: DisplayStyle,
    // воспроизведение
    pub player: PlayerKind,
    pub preferred_quality: String,
    pub default_skip_seconds: u32,
    pub auto_next_video: bool,
    pub remember_source: bool,
    pub remember_position: bool,
    pub default_speed: f64,
    // AniSkip
    pub aniskip_enabled: bool,
    pub aniskip_auto_skip: bool,
    // сеть
    pub api_connection: ApiConnection,
    pub image_mode: ImageMode,
    /// Шаблон прокси для режима Proxy, `{url}` — исходный адрес.
    pub image_proxy_template: String,
    // данные
    pub max_cache_mb: u64,
    // Shikimori
    pub shikimori_client_id: String,
    pub shikimori_client_secret: String,
    pub shikimori_sync_progress: bool,
    pub shikimori_last_import_nick: String,
    // уведомления (локальные напоминания о новых сериях в «Смотрю»)
    pub notify_new_episodes: bool,
    // обновления
    pub check_updates_on_start: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            theme: Theme::Dark,
            accent_color: "#FF8A00".into(),
            display_style: DisplayStyle::Cards,
            player: PlayerKind::Internal,
            preferred_quality: "1080".into(),
            default_skip_seconds: 85,
            auto_next_video: true,
            remember_source: true,
            remember_position: true,
            default_speed: 1.0,
            aniskip_enabled: true,
            aniskip_auto_skip: true,
            api_connection: ApiConnection::Auto,
            image_mode: ImageMode::Auto,
            image_proxy_template: "https://wsrv.nl/?url={url}".into(),
            max_cache_mb: 512,
            shikimori_client_id: String::new(),
            shikimori_client_secret: String::new(),
            shikimori_sync_progress: true,
            shikimori_last_import_nick: String::new(),
            notify_new_episodes: true,
            check_updates_on_start: true,
        }
    }
}

fn cell() -> &'static RwLock<Settings> {
    static S: OnceLock<RwLock<Settings>> = OnceLock::new();
    S.get_or_init(|| RwLock::new(store().get::<Settings>("app", "settings").unwrap_or_default()))
}

pub fn current() -> Settings {
    cell().read().clone()
}

pub fn update(f: impl FnOnce(&mut Settings)) {
    let mut guard = cell().write();
    f(&mut guard);
    store().set("app", "settings", &*guard);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partial_json_gets_defaults() {
        let s: Settings = serde_json::from_str(r#"{"auto_next_video":false}"#).unwrap();
        assert!(!s.auto_next_video);
        assert!(s.aniskip_enabled);
        assert_eq!(s.image_mode, ImageMode::Auto);
    }

    #[test]
    fn image_mode_labels() {
        assert_eq!(ImageMode::from_label("proxy"), ImageMode::Proxy);
        assert_eq!(ImageMode::from_label("???"), ImageMode::Auto);
    }
}

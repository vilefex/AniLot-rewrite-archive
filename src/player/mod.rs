//! Единый Rust-интерфейс управления воспроизведением для пяти ОС.
//!
//! Видео декодируется нативным движком и рисуется ВНУТРИ окна приложения: бэкенд отдаёт
//! RGBA-кадры, которые UI показывает как `Image`. Никаких WebView и отдельных окон.
//!
//! * Windows / Linux — libmpv (software render API, библиотека подгружается во время работы);
//! * macOS / iOS — AVFoundation (`AVPlayer` + `AVPlayerItemVideoOutput`, Objective-C мост);
//! * Android — Media3 / ExoPlayer (Kotlin-мост через JNI, кадры через `ImageReader`).

pub mod external;

#[cfg(not(any(target_os = "android", target_os = "ios", target_os = "macos")))]
pub mod mpv;

#[cfg(any(target_os = "macos", target_os = "ios"))]
pub mod apple;

#[cfg(target_os = "android")]
pub mod android;

use crate::streams::Headers;
use crate::util::Result;

#[derive(Clone, Debug, Default)]
pub struct MediaSource {
    pub url: String,
    /// Referer / User-Agent и прочие заголовки источника.
    pub headers: Headers,
    /// Позиция старта (секунды) — «запоминание позиции».
    pub start: f64,
}

#[derive(Clone, Debug, Default)]
pub struct PlaybackState {
    pub position: f64,
    pub duration: f64,
    pub paused: bool,
    pub buffering: bool,
    pub ended: bool,
    pub error: Option<String>,
}

pub struct VideoFrame {
    pub width: u32,
    pub height: u32,
    /// RGBA8, строки без выравнивания, альфа = 255.
    pub rgba: Vec<u8>,
}

/// Максимальный размер кадра, передаваемого в UI (экономит CPU на слабых устройствах).
pub const MAX_FRAME_W: u32 = 1280;
pub const MAX_FRAME_H: u32 = 720;

pub trait PlayerBackend {
    fn name(&self) -> &'static str;
    fn load(&mut self, source: &MediaSource) -> Result<()>;
    fn play(&mut self);
    fn pause(&mut self);
    fn seek(&mut self, secs: f64);
    fn set_rate(&mut self, rate: f64);
    fn set_volume(&mut self, _volume: f64) {}
    fn stop(&mut self);
    fn state(&mut self) -> PlaybackState;
    /// Новый кадр, если он появился с прошлого вызова.
    fn poll_frame(&mut self) -> Option<VideoFrame>;
}

#[cfg(any(target_os = "macos", target_os = "ios"))]
pub fn create_backend() -> Result<Box<dyn PlayerBackend>> {
    Ok(Box::new(apple::AvBackend::new()?))
}

#[cfg(target_os = "android")]
pub fn create_backend() -> Result<Box<dyn PlayerBackend>> {
    Ok(Box::new(android::Media3Backend::new()?))
}

#[cfg(not(any(target_os = "android", target_os = "ios", target_os = "macos")))]
pub fn create_backend() -> Result<Box<dyn PlayerBackend>> {
    Ok(Box::new(mpv::MpvBackend::new()?))
}

/// Размер кадра, вписанный в `MAX_FRAME_*` с сохранением пропорций (чётные значения).
pub fn fit_frame(w: u32, h: u32) -> (u32, u32) {
    if w == 0 || h == 0 {
        return (0, 0);
    }
    let scale = (MAX_FRAME_W as f64 / w as f64).min(MAX_FRAME_H as f64 / h as f64).min(1.0);
    let fw = ((w as f64 * scale) as u32).max(2) & !1;
    let fh = ((h as f64 * scale) as u32).max(2) & !1;
    (fw, fh)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_fit() {
        assert_eq!(fit_frame(1920, 1080), (1280, 720));
        assert_eq!(fit_frame(640, 360), (640, 360));
        assert_eq!(fit_frame(0, 10), (0, 0));
        let (w, h) = fit_frame(1919, 1079);
        assert!(w % 2 == 0 && h % 2 == 0 && w <= MAX_FRAME_W && h <= MAX_FRAME_H);
    }
}

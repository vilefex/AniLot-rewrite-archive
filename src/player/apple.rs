//! macOS / iOS: AVFoundation через Objective-C мост (`platform/apple/anilot_av.m`).
//! `AVPlayer` декодирует поток (в том числе HLS), `AVPlayerItemVideoOutput` отдаёт BGRA-кадры,
//! которые мост конвертирует в RGBA и (при необходимости) уменьшает целым шагом.

use super::{MediaSource, PlaybackState, PlayerBackend, VideoFrame, MAX_FRAME_H, MAX_FRAME_W};
use crate::util::{AniError, Result};
use std::ffi::{c_char, c_double, c_int, c_void, CStr, CString};

extern "C" {
    fn anilot_av_create() -> *mut c_void;
    fn anilot_av_destroy(p: *mut c_void);
    fn anilot_av_load(p: *mut c_void, url: *const c_char, headers: *const c_char, start: c_double) -> c_int;
    fn anilot_av_play(p: *mut c_void);
    fn anilot_av_pause(p: *mut c_void);
    fn anilot_av_seek(p: *mut c_void, secs: c_double);
    fn anilot_av_set_rate(p: *mut c_void, rate: c_double);
    fn anilot_av_set_volume(p: *mut c_void, volume: c_double);
    fn anilot_av_stop(p: *mut c_void);
    fn anilot_av_state(
        p: *mut c_void,
        pos: *mut c_double,
        dur: *mut c_double,
        paused: *mut c_int,
        buffering: *mut c_int,
        ended: *mut c_int,
        failed: *mut c_int,
    );
    fn anilot_av_error(p: *mut c_void) -> *const c_char;
    fn anilot_av_copy_frame(p: *mut c_void, dst: *mut u8, cap_len: c_int, max_w: c_int, max_h: c_int, out_w: *mut c_int, out_h: *mut c_int) -> c_int;
    #[allow(dead_code)]
    fn anilot_open_url(url: *const c_char) -> c_int;
}

pub struct AvBackend {
    p: *mut c_void,
    buf: Vec<u8>,
}

impl AvBackend {
    pub fn new() -> Result<Self> {
        let p = unsafe { anilot_av_create() };
        if p.is_null() {
            return Err(AniError::Unsupported("не удалось создать AVPlayer".into()));
        }
        Ok(AvBackend { p, buf: vec![0u8; (MAX_FRAME_W * MAX_FRAME_H * 4) as usize] })
    }

    fn last_error(&self) -> Option<String> {
        let c = unsafe { anilot_av_error(self.p) };
        if c.is_null() {
            return None;
        }
        let s = unsafe { CStr::from_ptr(c) }.to_string_lossy().into_owned();
        (!s.is_empty()).then_some(s)
    }
}

impl Drop for AvBackend {
    fn drop(&mut self) {
        unsafe { anilot_av_destroy(self.p) };
    }
}

impl PlayerBackend for AvBackend {
    fn name(&self) -> &'static str {
        "AVFoundation"
    }

    fn load(&mut self, source: &MediaSource) -> Result<()> {
        let url = CString::new(source.url.as_str()).map_err(|e| AniError::Parse(e.to_string()))?;
        let headers: String = source.headers.iter().map(|(k, v)| format!("{k}: {v}\n")).collect();
        let headers = CString::new(headers).unwrap_or_default();
        let rc = unsafe { anilot_av_load(self.p, url.as_ptr(), headers.as_ptr(), source.start) };
        if rc != 0 {
            return Err(AniError::Unsupported(self.last_error().unwrap_or_else(|| "не удалось открыть поток".into())));
        }
        Ok(())
    }

    fn play(&mut self) {
        unsafe { anilot_av_play(self.p) }
    }
    fn pause(&mut self) {
        unsafe { anilot_av_pause(self.p) }
    }
    fn seek(&mut self, secs: f64) {
        unsafe { anilot_av_seek(self.p, secs) }
    }
    fn set_rate(&mut self, rate: f64) {
        unsafe { anilot_av_set_rate(self.p, rate) }
    }
    fn set_volume(&mut self, volume: f64) {
        unsafe { anilot_av_set_volume(self.p, volume) }
    }
    fn stop(&mut self) {
        unsafe { anilot_av_stop(self.p) }
    }

    fn state(&mut self) -> PlaybackState {
        let (mut pos, mut dur) = (0.0f64, 0.0f64);
        let (mut paused, mut buffering, mut ended, mut failed) = (0 as c_int, 0 as c_int, 0 as c_int, 0 as c_int);
        unsafe { anilot_av_state(self.p, &mut pos, &mut dur, &mut paused, &mut buffering, &mut ended, &mut failed) };
        PlaybackState {
            position: pos,
            duration: dur,
            paused: paused != 0,
            buffering: buffering != 0,
            ended: ended != 0,
            error: if failed != 0 { self.last_error().or(Some("ошибка воспроизведения".into())) } else { None },
        }
    }

    fn poll_frame(&mut self) -> Option<VideoFrame> {
        let (mut w, mut h) = (0 as c_int, 0 as c_int);
        let rc = unsafe {
            anilot_av_copy_frame(self.p, self.buf.as_mut_ptr(), self.buf.len() as c_int, MAX_FRAME_W as c_int, MAX_FRAME_H as c_int, &mut w, &mut h)
        };
        if rc != 1 || w <= 0 || h <= 0 {
            return None;
        }
        let len = (w as usize) * (h as usize) * 4;
        Some(VideoFrame { width: w as u32, height: h as u32, rgba: self.buf[..len].to_vec() })
    }
}

/// Открывает URL системным способом (внешние плееры по схемам, страницы в браузере).
pub fn open_url(url: &str) -> Result<()> {
    let c = CString::new(url).map_err(|e| AniError::Parse(e.to_string()))?;
    let rc = unsafe { anilot_open_url(c.as_ptr()) };
    if rc == 1 {
        Ok(())
    } else {
        Err(AniError::Unsupported("система не смогла открыть ссылку (приложение не установлено?)".into()))
    }
}

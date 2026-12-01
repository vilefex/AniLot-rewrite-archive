//! Windows / Linux: libmpv. Библиотека подгружается динамически (`libloading`), поэтому сборка
//! не требует установленного libmpv; при его отсутствии приложение предлагает внешний плеер.
//! Кадры рисуются через software render API (`vo=libmpv`) прямо в буфер RGBA.

use super::{fit_frame, MediaSource, PlaybackState, PlayerBackend, VideoFrame};
use crate::util::{AniError, Result};
use libloading::Library;
use std::ffi::{c_char, c_int, c_void, CStr, CString};
use std::ptr::null_mut;

#[repr(C)]
struct RenderParam {
    ty: c_int,
    data: *mut c_void,
}

#[repr(C)]
struct Event {
    event_id: c_int,
    error: c_int,
    reply_userdata: u64,
    data: *mut c_void,
}

#[repr(C)]
struct EndFile {
    reason: c_int,
    error: c_int,
}

const PARAM_API_TYPE: c_int = 1;
const PARAM_SW_SIZE: c_int = 17;
const PARAM_SW_FORMAT: c_int = 18;
const PARAM_SW_STRIDE: c_int = 19;
const PARAM_SW_POINTER: c_int = 20;
const FORMAT_FLAG: c_int = 3;
const FORMAT_INT64: c_int = 4;
const FORMAT_DOUBLE: c_int = 5;
const UPDATE_FRAME: u64 = 1;
const EVENT_END_FILE: c_int = 7;
const END_REASON_ERROR: c_int = 4;

struct Api {
    _lib: Library,
    create: unsafe extern "C" fn() -> *mut c_void,
    initialize: unsafe extern "C" fn(*mut c_void) -> c_int,
    terminate_destroy: unsafe extern "C" fn(*mut c_void),
    set_option_string: unsafe extern "C" fn(*mut c_void, *const c_char, *const c_char) -> c_int,
    set_property_string: unsafe extern "C" fn(*mut c_void, *const c_char, *const c_char) -> c_int,
    command: unsafe extern "C" fn(*mut c_void, *mut *const c_char) -> c_int,
    get_property: unsafe extern "C" fn(*mut c_void, *const c_char, c_int, *mut c_void) -> c_int,
    wait_event: unsafe extern "C" fn(*mut c_void, f64) -> *mut Event,
    error_string: unsafe extern "C" fn(c_int) -> *const c_char,
    render_create: unsafe extern "C" fn(*mut *mut c_void, *mut c_void, *mut RenderParam) -> c_int,
    render_update: unsafe extern "C" fn(*mut c_void) -> u64,
    render: unsafe extern "C" fn(*mut c_void, *mut RenderParam) -> c_int,
    render_free: unsafe extern "C" fn(*mut c_void),
}

macro_rules! sym {
    ($lib:expr, $name:literal, $t:ty) => {
        *$lib
            .get::<$t>(concat!($name, "\0").as_bytes())
            .map_err(|e| AniError::Unsupported(format!("libmpv: символ {} не найден ({e})", $name)))?
    };
}

impl Api {
    fn load() -> Result<Api> {
        let names: &[&str] = if cfg!(windows) {
            &["libmpv-2.dll", "mpv-2.dll", "mpv-1.dll"]
        } else {
            &["libmpv.so.2", "libmpv.so.1", "libmpv.so"]
        };
        let lib = names
            .iter()
            .find_map(|n| unsafe { Library::new(n).ok() })
            .ok_or_else(|| AniError::Unsupported("libmpv не найден. Установите libmpv или выберите внешний плеер.".into()))?;
        unsafe {
            let create = sym!(lib, "mpv_create", unsafe extern "C" fn() -> *mut c_void);
            let initialize = sym!(lib, "mpv_initialize", unsafe extern "C" fn(*mut c_void) -> c_int);
            let terminate_destroy = sym!(lib, "mpv_terminate_destroy", unsafe extern "C" fn(*mut c_void));
            let set_option_string = sym!(lib, "mpv_set_option_string", unsafe extern "C" fn(*mut c_void, *const c_char, *const c_char) -> c_int);
            let set_property_string = sym!(lib, "mpv_set_property_string", unsafe extern "C" fn(*mut c_void, *const c_char, *const c_char) -> c_int);
            let command = sym!(lib, "mpv_command", unsafe extern "C" fn(*mut c_void, *mut *const c_char) -> c_int);
            let get_property = sym!(lib, "mpv_get_property", unsafe extern "C" fn(*mut c_void, *const c_char, c_int, *mut c_void) -> c_int);
            let wait_event = sym!(lib, "mpv_wait_event", unsafe extern "C" fn(*mut c_void, f64) -> *mut Event);
            let error_string = sym!(lib, "mpv_error_string", unsafe extern "C" fn(c_int) -> *const c_char);
            let render_create = sym!(lib, "mpv_render_context_create", unsafe extern "C" fn(*mut *mut c_void, *mut c_void, *mut RenderParam) -> c_int);
            let render_update = sym!(lib, "mpv_render_context_update", unsafe extern "C" fn(*mut c_void) -> u64);
            let render = sym!(lib, "mpv_render_context_render", unsafe extern "C" fn(*mut c_void, *mut RenderParam) -> c_int);
            let render_free = sym!(lib, "mpv_render_context_free", unsafe extern "C" fn(*mut c_void));
            Ok(Api {
                create, initialize, terminate_destroy, set_option_string, set_property_string, command, get_property, wait_event, error_string, render_create, render_update, render, render_free,
                _lib: lib,
            })
        }
    }
}

fn cstr(s: &str) -> CString {
    CString::new(s.replace('\0', "")).unwrap_or_default()
}

/// Список строк в синтаксисе mpv с префиксом длины `%N%`, чтобы запятые внутри значений не ломали разбор.
pub fn encode_list(items: &[String]) -> String {
    items.iter().map(|i| format!("%{}%{}", i.len(), i)).collect::<Vec<_>>().join(",")
}

pub struct MpvBackend {
    api: Api,
    handle: *mut c_void,
    render: *mut c_void,
    buf: Vec<u8>,
    loaded: bool,
    error: Option<String>,
    force_frame: bool,
    /// Размер кадра для UI, посчитанный один раз на файл.
    frame_dims: (u32, u32),
}

impl MpvBackend {
    pub fn new() -> Result<Self> {
        let api = Api::load()?;
        unsafe {
            let handle = (api.create)();
            if handle.is_null() {
                return Err(AniError::Unsupported("mpv_create вернул NULL".into()));
            }
            let mut be = MpvBackend { api, handle, render: null_mut(), buf: Vec::new(), loaded: false, error: None, force_frame: false, frame_dims: (0, 0) };
            for (k, v) in [
                ("vo", "libmpv"),
                ("hwdec", "no"),
                ("keep-open", "yes"),
                ("idle", "yes"),
                ("terminal", "no"),
                ("audio-client-name", "AniLot"),
                ("load-unsafe-playlists", "yes"),
                // быстрый и лёгкий масштабатор для программного рендера
                ("sws-allow-zimg", "no"),
                ("sws-scaler", "bilinear"),
                ("sws-fast", "yes"),
                ("vd-lavc-fast", "yes"),
                // буфер для сетевых потоков, чтобы не было подвисаний на HLS
                ("cache", "yes"),
                ("demuxer-readahead-secs", "30"),
                ("demuxer-max-bytes", "100MiB"),
                ("demuxer-lavf-o", "protocol_whitelist=file,http,https,tls,tcp,crypto,data"),
            ] {
                (be.api.set_option_string)(be.handle, cstr(k).as_ptr(), cstr(v).as_ptr());
            }
            let rc = (be.api.initialize)(be.handle);
            if rc < 0 {
                return Err(AniError::Unsupported(format!("mpv_initialize: {}", be.err_text(rc))));
            }
            let api_type = cstr("sw");
            let mut params = [
                RenderParam { ty: PARAM_API_TYPE, data: api_type.as_ptr() as *mut c_void },
                RenderParam { ty: 0, data: null_mut() },
            ];
            let mut ctx: *mut c_void = null_mut();
            let rc = (be.api.render_create)(&mut ctx, be.handle, params.as_mut_ptr());
            if rc < 0 {
                return Err(AniError::Unsupported(format!("mpv_render_context_create: {}", be.err_text(rc))));
            }
            be.render = ctx;
            Ok(be)
        }
    }

    fn err_text(&self, code: c_int) -> String {
        unsafe {
            let p = (self.api.error_string)(code);
            if p.is_null() {
                format!("код {code}")
            } else {
                CStr::from_ptr(p).to_string_lossy().into_owned()
            }
        }
    }

    fn set_prop(&self, name: &str, value: &str) -> c_int {
        unsafe { (self.api.set_property_string)(self.handle, cstr(name).as_ptr(), cstr(value).as_ptr()) }
    }

    fn command(&self, args: &[&str]) -> c_int {
        let owned: Vec<CString> = args.iter().map(|a| cstr(a)).collect();
        let mut ptrs: Vec<*const c_char> = owned.iter().map(|c| c.as_ptr()).collect();
        ptrs.push(std::ptr::null());
        unsafe { (self.api.command)(self.handle, ptrs.as_mut_ptr()) }
    }

    fn get_f64(&self, name: &str) -> Option<f64> {
        let mut v: f64 = 0.0;
        let rc = unsafe { (self.api.get_property)(self.handle, cstr(name).as_ptr(), FORMAT_DOUBLE, &mut v as *mut f64 as *mut c_void) };
        (rc >= 0).then_some(v)
    }

    fn get_i64(&self, name: &str) -> Option<i64> {
        let mut v: i64 = 0;
        let rc = unsafe { (self.api.get_property)(self.handle, cstr(name).as_ptr(), FORMAT_INT64, &mut v as *mut i64 as *mut c_void) };
        (rc >= 0).then_some(v)
    }

    fn get_flag(&self, name: &str) -> bool {
        let mut v: c_int = 0;
        let rc = unsafe { (self.api.get_property)(self.handle, cstr(name).as_ptr(), FORMAT_FLAG, &mut v as *mut c_int as *mut c_void) };
        rc >= 0 && v != 0
    }

    fn drain_events(&mut self) {
        loop {
            let ev = unsafe { (self.api.wait_event)(self.handle, 0.0) };
            if ev.is_null() {
                break;
            }
            let (id, data) = unsafe { ((*ev).event_id, (*ev).data) };
            if id == 0 {
                break;
            }
            if id == EVENT_END_FILE && !data.is_null() {
                let end = unsafe { &*(data as *const EndFile) };
                if end.reason == END_REASON_ERROR {
                    self.error = Some(format!("Ошибка воспроизведения: {}", self.err_text(end.error)));
                }
            }
        }
    }
}

impl Drop for MpvBackend {
    fn drop(&mut self) {
        unsafe {
            if !self.render.is_null() {
                (self.api.render_free)(self.render);
            }
            if !self.handle.is_null() {
                (self.api.terminate_destroy)(self.handle);
            }
        }
    }
}

impl PlayerBackend for MpvBackend {
    fn name(&self) -> &'static str {
        "libmpv"
    }

    fn load(&mut self, source: &MediaSource) -> Result<()> {
        self.error = None;
        let mut extra: Vec<String> = Vec::new();
        let (mut ua, mut referer) = (String::new(), String::new());
        for (k, v) in &source.headers {
            match k.to_lowercase().as_str() {
                "user-agent" => ua = v.clone(),
                "referer" => referer = v.clone(),
                _ => extra.push(format!("{k}: {v}")),
            }
        }
        self.set_prop("user-agent", &ua);
        self.set_prop("referrer", &referer);
        self.set_prop("http-header-fields", &encode_list(&extra));
        self.set_prop("start", &format!("{}", source.start.max(0.0)));
        let rc = self.command(&["loadfile", &source.url, "replace"]);
        if rc < 0 {
            return Err(AniError::Unsupported(format!("loadfile: {}", self.err_text(rc))));
        }
        self.set_prop("pause", "no");
        self.loaded = true;
        self.force_frame = true;
        self.frame_dims = (0, 0);
        Ok(())
    }

    fn play(&mut self) {
        self.set_prop("pause", "no");
    }
    fn pause(&mut self) {
        self.set_prop("pause", "yes");
    }
    fn seek(&mut self, secs: f64) {
        self.command(&["seek", &format!("{}", secs.max(0.0)), "absolute+exact"]);
        self.force_frame = true;
    }
    fn set_rate(&mut self, rate: f64) {
        self.set_prop("speed", &format!("{rate}"));
    }
    fn set_volume(&mut self, volume: f64) {
        self.set_prop("volume", &format!("{}", (volume * 100.0).clamp(0.0, 130.0)));
    }
    fn stop(&mut self) {
        self.command(&["stop"]);
        self.loaded = false;
    }

    fn state(&mut self) -> PlaybackState {
        self.drain_events();
        let position = self.get_f64("time-pos").unwrap_or(0.0);
        let duration = self.get_f64("duration").unwrap_or(0.0);
        let paused = self.get_flag("pause");
        let buffering = self.loaded && (self.get_flag("paused-for-cache") || (self.get_flag("core-idle") && !paused && duration == 0.0));
        let ended = self.loaded && self.get_flag("eof-reached");
        PlaybackState { position, duration, paused, buffering, ended, error: self.error.clone() }
    }

    fn poll_frame(&mut self) -> Option<VideoFrame> {
        if self.render.is_null() || !self.loaded {
            return None;
        }
        let flags = unsafe { (self.api.render_update)(self.render) };
        if flags & UPDATE_FRAME == 0 && !self.force_frame {
            return None;
        }
        if self.frame_dims.0 == 0 {
            let dw = self.get_i64("dwidth").unwrap_or(0).max(0) as u32;
            let dh = self.get_i64("dheight").unwrap_or(0).max(0) as u32;
            self.frame_dims = fit_frame(dw, dh);
        }
        let (w, h) = self.frame_dims;
        if w == 0 {
            return None;
        }
        self.force_frame = false;
        let len = (w * h * 4) as usize;
        self.buf.resize(len, 0);
        let mut size = [w as c_int, h as c_int];
        let fmt = cstr("rgb0");
        let mut stride: usize = (w * 4) as usize;
        let mut params = [
            RenderParam { ty: PARAM_SW_SIZE, data: size.as_mut_ptr() as *mut c_void },
            RenderParam { ty: PARAM_SW_FORMAT, data: fmt.as_ptr() as *mut c_void },
            RenderParam { ty: PARAM_SW_STRIDE, data: &mut stride as *mut usize as *mut c_void },
            RenderParam { ty: PARAM_SW_POINTER, data: self.buf.as_mut_ptr() as *mut c_void },
            RenderParam { ty: 0, data: null_mut() },
        ];
        let rc = unsafe { (self.api.render)(self.render, params.as_mut_ptr()) };
        if rc < 0 {
            return None;
        }
        // rgb0: четвёртый байт не определён — делаем кадр непрозрачным.
        for px in self.buf.chunks_exact_mut(4) {
            px[3] = 255;
        }
        // Передаём буфер кадра без дополнительного клонирования.
        Some(VideoFrame { width: w, height: h, rgba: std::mem::take(&mut self.buf) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn list_encoding_protects_commas() {
        let l = encode_list(&["X-A: a,b".to_string(), "X-B: c".to_string()]);
        assert_eq!(l, "%8%X-A: a,b,%6%X-B: c");
    }
}

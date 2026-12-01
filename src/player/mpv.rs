//! Windows / Linux: libmpv. Библиотека подгружается динамически (`libloading`), поэтому сборка
//! не требует установленного libmpv; при его отсутствии приложение предлагает внешний плеер.
//! Кадры рисуются через software render API (`vo=libmpv`) прямо в буфер RGBA.

use super::{fit_frame, MediaSource, PlaybackState, PlayerBackend, VideoFrame};
use crate::util::{AniError, Result};
use libloading::Library;
use parking_lot::{Condvar, Mutex};
use std::ffi::{c_char, c_int, c_void, CStr, CString};
use std::ptr::null_mut;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;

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
    render_set_update_callback: unsafe extern "C" fn(*mut c_void, Option<unsafe extern "C" fn(*mut c_void)>, *mut c_void),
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
            let render_set_update_callback = sym!(
                lib,
                "mpv_render_context_set_update_callback",
                unsafe extern "C" fn(*mut c_void, Option<unsafe extern "C" fn(*mut c_void)>, *mut c_void)
            );
            Ok(Api {
                create, initialize, terminate_destroy, set_option_string, set_property_string, command, get_property, wait_event, error_string, render_create, render_update, render, render_free, render_set_update_callback,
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

/// Состояние, общее для UI-потока и потока отрисовки.
struct Shared {
    stop: AtomicBool,
    loaded: AtomicBool,
    /// Нужно отрисовать кадр, даже если mpv не сообщил о новом (после load/seek).
    force: AtomicBool,
    /// Размер кадра нужно пересчитать (новый файл).
    dims: Mutex<(u32, u32)>,
    wake: Mutex<bool>,
    cv: Condvar,
    /// Последний готовый кадр. Устаревшие кадры затираются — UI всегда берёт самый свежий.
    frame: Mutex<Option<VideoFrame>>,
}

impl Shared {
    fn new() -> Self {
        Shared {
            stop: AtomicBool::new(false),
            loaded: AtomicBool::new(false),
            force: AtomicBool::new(false),
            dims: Mutex::new((0, 0)),
            wake: Mutex::new(false),
            cv: Condvar::new(),
            frame: Mutex::new(None),
        }
    }

    fn notify(&self) {
        *self.wake.lock() = true;
        self.cv.notify_one();
    }
}

/// Колбэк mpv «появился новый кадр». Вызывается из потоков mpv и не имеет права обращаться к mpv API.
unsafe extern "C" fn on_render_update(ctx: *mut c_void) {
    if !ctx.is_null() {
        (*(ctx as *const Shared)).notify();
    }
}

/// Сырой указатель mpv, который безопасно переносить между потоками (клиентский API mpv потокобезопасен).
#[derive(Clone, Copy)]
struct Raw(*mut c_void);
unsafe impl Send for Raw {}
impl Raw {
    fn ptr(&self) -> *mut c_void {
        self.0
    }
}

/// Поток отрисовки: ждёт колбэк mpv, рисует кадр в RGBA и кладёт его в `Shared::frame`.
/// Так тяжёлые масштабирование и конвертация не блокируют UI-поток, а смена кадров
/// идёт ровно тогда, когда их просит mpv, а не по таймеру интерфейса — это убирает рывки.
fn render_loop(api: Arc<Api>, render: Raw, shared: Arc<Shared>) {
    let render = render.ptr();
    loop {
        {
            let mut woke = shared.wake.lock();
            if !*woke && !shared.stop.load(Ordering::Acquire) {
                shared.cv.wait_for(&mut woke, Duration::from_millis(100));
            }
            *woke = false;
        }
        if shared.stop.load(Ordering::Acquire) {
            break;
        }
        if !shared.loaded.load(Ordering::Acquire) {
            continue;
        }
        let flags = unsafe { (api.render_update)(render) };
        let forced = shared.force.load(Ordering::Acquire);
        if flags & UPDATE_FRAME == 0 && !forced {
            continue;
        }
        let dims = *shared.dims.lock();
        if dims.0 == 0 {
            // Видео ещё не сконфигурировано: повторим на следующем пробуждении.
            shared.force.store(true, Ordering::Release);
            continue;
        }
        shared.force.store(false, Ordering::Release);
        let (w, h) = dims;
        let mut buf = vec![0u8; (w * h * 4) as usize];
        let mut size = [w as c_int, h as c_int];
        let fmt = cstr("rgb0");
        let mut stride: usize = (w * 4) as usize;
        let mut params = [
            RenderParam { ty: PARAM_SW_SIZE, data: size.as_mut_ptr() as *mut c_void },
            RenderParam { ty: PARAM_SW_FORMAT, data: fmt.as_ptr() as *mut c_void },
            RenderParam { ty: PARAM_SW_STRIDE, data: &mut stride as *mut usize as *mut c_void },
            RenderParam { ty: PARAM_SW_POINTER, data: buf.as_mut_ptr() as *mut c_void },
            RenderParam { ty: 0, data: null_mut() },
        ];
        let rc = unsafe { (api.render)(render, params.as_mut_ptr()) };
        if rc < 0 {
            continue;
        }
        // rgb0: четвёртый байт не определён — делаем кадр непрозрачным (уже вне UI-потока).
        for px in buf.chunks_exact_mut(4) {
            px[3] = 255;
        }
        if shared.loaded.load(Ordering::Acquire) {
            *shared.frame.lock() = Some(VideoFrame { width: w, height: h, rgba: buf });
        }
    }
}

pub struct MpvBackend {
    api: Arc<Api>,
    handle: *mut c_void,
    render: *mut c_void,
    loaded: bool,
    error: Option<String>,
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
    frame_dims: (u32, u32),
}

/// Настройки mpv для программного рендера и сетевых потоков (HLS Kodik/Libria и MP4).
fn base_options() -> Vec<(&'static str, String)> {
    // Список в синтаксисе mpv: значение с запятыми защищено префиксом длины.
    let whitelist = "file,crypto,data,http,https,tcp,tls,httpproxy".to_string();
    let lavf = format!("protocol_whitelist=%{}%{whitelist},allowed_extensions=ALL", whitelist.len());
    vec![
        ("vo", "libmpv".into()),
        // Декодирование на GPU с копированием кадра в память — работает с software render API.
        // Если драйвер не поддерживает, mpv сам откатится на программное декодирование.
        ("hwdec", "auto-copy-safe".into()),
        ("keep-open", "yes".into()),
        ("idle", "yes".into()),
        ("terminal", "no".into()),
        ("audio-client-name", "AniLot".into()),
        ("load-unsafe-playlists", "yes".into()),
        // быстрый масштабатор для программного рендера; `vd-lavc-fast` убран — он даёт артефакты
        ("sws-allow-zimg", "no".into()),
        ("sws-scaler", "bilinear".into()),
        ("sws-fast", "yes".into()),
        // синхронизация по звуку, лишние кадры отбрасываются на выводе, а не в декодере
        ("video-sync", "audio".into()),
        ("framedrop", "vo".into()),
        // буфер: при нехватке данных пауза, пока не накопится запас — вместо «заикания»
        ("cache", "yes".into()),
        ("cache-pause", "yes".into()),
        ("cache-pause-wait", "4".into()),
        ("demuxer-readahead-secs", "60".into()),
        ("demuxer-max-bytes", "150MiB".into()),
        ("demuxer-max-back-bytes", "48MiB".into()),
        // сетевой таймаут передаётся и HLS-сегментам (rw_timeout)
        ("network-timeout", "20".into()),
        ("demuxer-lavf-o", lavf),
        ("stream-lavf-o", "reconnect=1,reconnect_streamed=1,reconnect_delay_max=5".into()),
    ]
}

impl MpvBackend {
    pub fn new() -> Result<Self> {
        let api = Arc::new(Api::load()?);
        unsafe {
            let handle = (api.create)();
            if handle.is_null() {
                return Err(AniError::Unsupported("mpv_create вернул NULL".into()));
            }
            let mut be = MpvBackend { api, handle, render: null_mut(), loaded: false, error: None, shared: Arc::new(Shared::new()), thread: None, frame_dims: (0, 0) };
            for (k, v) in base_options() {
                let rc = (be.api.set_option_string)(be.handle, cstr(k).as_ptr(), cstr(&v).as_ptr());
                if rc < 0 {
                    log::debug!("mpv: опция {k} не принята: {}", be.err_text(rc));
                }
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
            // `Shared` живёт в `be` до конца Drop, поэтому сырой указатель остаётся валидным.
            (be.api.render_set_update_callback)(ctx, Some(on_render_update), Arc::as_ptr(&be.shared) as *mut c_void);
            let (api, shared) = (be.api.clone(), be.shared.clone());
            let r = Raw(ctx);
            be.thread = Some(
                std::thread::Builder::new()
                    .name("anilot-mpv-render".into())
                    .spawn(move || render_loop(api, r, shared))
                    .map_err(|e| AniError::Unsupported(format!("поток отрисовки: {e}")))?,
            );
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

    fn get_i64(&self, name: &str) -> Option<i64> {
        let mut v: i64 = 0;
        let rc = unsafe { (self.api.get_property)(self.handle, cstr(name).as_ptr(), FORMAT_INT64, &mut v as *mut i64 as *mut c_void) };
        (rc >= 0).then_some(v)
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
        // Сначала останавливаем поток отрисовки, потом освобождаем контекст и сам mpv.
        self.shared.stop.store(true, Ordering::Release);
        self.shared.notify();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        unsafe {
            if !self.render.is_null() {
                (self.api.render_set_update_callback)(self.render, None, null_mut());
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
        *self.shared.frame.lock() = None;
        self.frame_dims = (0, 0);
        *self.shared.dims.lock() = (0, 0);
        self.shared.force.store(true, Ordering::Release);
        self.shared.loaded.store(true, Ordering::Release);
        self.shared.notify();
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
        self.shared.force.store(true, Ordering::Release);
        self.shared.notify();
    }
    fn set_rate(&mut self, rate: f64) {
        self.set_prop("speed", &format!("{rate}"));
    }
    fn set_volume(&mut self, volume: f64) {
        self.set_prop("volume", &format!("{}", (volume * 100.0).clamp(0.0, 130.0)));
    }
    fn stop(&mut self) {
        self.shared.loaded.store(false, Ordering::Release);
        *self.shared.frame.lock() = None;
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
        if !self.loaded {
            return None;
        }
        // Свойства mpv читаются из основного потока: обычный mpv_get_property нельзя
        // вызывать из render-потока (он зарезервирован для render API).
        if self.frame_dims.0 == 0 {
            let dw = self.get_i64("dwidth").unwrap_or(0).max(0) as u32;
            let dh = self.get_i64("dheight").unwrap_or(0).max(0) as u32;
            self.frame_dims = fit_frame(dw, dh);
            if self.frame_dims.0 > 0 {
                *self.shared.dims.lock() = self.frame_dims;
                self.shared.force.store(true, Ordering::Release);
                self.shared.notify();
            }
        }
        // Кадр уже отрисован потоком отрисовки — здесь только забираем его.
        self.shared.frame.lock().take()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lavf_options_protect_whitelist() {
        let opts = base_options();
        let (_, v) = opts.iter().find(|(k, _)| *k == "demuxer-lavf-o").unwrap();
        // длина в префиксе должна совпадать с длиной списка протоколов
        let list = "file,crypto,data,http,https,tcp,tls,httpproxy";
        assert!(v.starts_with(&format!("protocol_whitelist=%{}%{list},", list.len())));
        assert!(v.contains("allowed_extensions=ALL"));
    }

    #[test]
    fn list_encoding_protects_commas() {
        let l = encode_list(&["X-A: a,b".to_string(), "X-B: c".to_string()]);
        assert_eq!(l, "%8%X-A: a,b,%6%X-B: c");
    }
}

//! Связка интерфейса Slint с бизнес-логикой. Все вызовы UI выполняются в главном потоке;
//! сеть и тяжёлые операции — в tokio, результаты возвращаются через `upgrade_in_event_loop`.

use crate::anixart::api::api;
use crate::anixart::{Episode, EpisodeType, ListStatus, Release, ScheduleDay, Source};
use crate::aniskip::{self, SkipAction, SkipController};
use crate::images::{self, loader, Decoded};
use crate::player::{self, external, MediaSource, PlayerBackend, VideoFrame};
use crate::settings::{self, ApiConnection, DisplayStyle, ImageMode, PlayerKind, Settings, Theme as ThemeKind};
use crate::shikimori::{client as shiki, sync};
use crate::storage::store;
use crate::streams::{self, Markers, Registry, Stream, StreamKind};
use crate::subtitles::{SubtitleRef, SubtitleTrack};
use crate::ui::*;
use crate::util::{fmt_time, now_secs, runtime, AniError};
use crate::{downloads, updates};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use slint::{ComponentHandle, Model, ModelRc, Rgba8Pixel, SharedPixelBuffer, SharedString, Timer, TimerMode, VecModel, Weak};
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::atomic::{AtomicI64, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

// ───────────────────────── модели UI (только главный поток) ─────────────────────────

#[derive(Clone)]
struct Models {
    home: Rc<VecModel<Card>>,
    search: Rc<VecModel<Card>>,
    schedule: Rc<VecModel<Card>>,
    bookmarks: Rc<VecModel<Card>>,
    downloads: Rc<VecModel<DownloadRow>>,
    rel_types: Rc<VecModel<ChoiceRow>>,
    rel_sources: Rc<VecModel<ChoiceRow>>,
    rel_episodes: Rc<VecModel<EpisodeRow>>,
    schedule_days: Rc<VecModel<SharedString>>,
    quality: Rc<VecModel<SharedString>>,
    subtitles: Rc<VecModel<SharedString>>,
}

thread_local! {
    static MODELS: RefCell<Option<Models>> = const { RefCell::new(None) };
    static PLAYER: RefCell<Option<PlayerCtl>> = const { RefCell::new(None) };
    static TIMER: Timer = Timer::default();
    static FRAME_TIMER: Timer = Timer::default();
}

fn models() -> Models {
    MODELS.with(|m| m.borrow().clone().expect("модели UI не инициализированы"))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ListKind {
    Home = 0,
    Search = 1,
    Bookmarks = 2,
    Schedule = 3,
}

fn list_model(m: &Models, k: ListKind) -> Rc<VecModel<Card>> {
    match k {
        ListKind::Home => m.home.clone(),
        ListKind::Search => m.search.clone(),
        ListKind::Bookmarks => m.bookmarks.clone(),
        ListKind::Schedule => m.schedule.clone(),
    }
}

// ───────────────────────── общее состояние ─────────────────────────

static PAGES: [AtomicU32; 4] = [AtomicU32::new(0), AtomicU32::new(0), AtomicU32::new(0), AtomicU32::new(0)];
static BOOKMARK_STATUS: AtomicI64 = AtomicI64::new(1);
static SEARCH_QUERY: Mutex<String> = Mutex::new(String::new());
static SCHEDULE: Mutex<Vec<ScheduleDay>> = Mutex::new(Vec::new());
static RELEASE: Mutex<Option<ReleaseCtx>> = Mutex::new(None);

struct ReleaseCtx {
    release: Release,
    types: Vec<EpisodeType>,
    sources: Vec<Source>,
    episodes: Vec<Episode>,
    type_id: i64,
    source_id: i64,
}

#[derive(Serialize, Deserialize)]
struct Remembered {
    type_id: i64,
    type_name: String,
    source_id: i64,
    source_name: String,
}

#[derive(Clone)]
#[allow(dead_code)]
struct EpisodeCtx {
    release: Release,
    type_id: i64,
    source_id: i64,
    position: i64,
    episode_name: String,
    episodes: Vec<Episode>,
}

struct PlayJob {
    ctx: EpisodeCtx,
    title: String,
    streams: Vec<Stream>,
    index: usize,
    subtitles: Vec<SubtitleRef>,
    markers: Markers,
    start: f64,
}

struct CardData {
    id: i64,
    title: String,
    subtitle: String,
    poster: String,
}

fn cards_from(list: &[Release]) -> Vec<CardData> {
    list.iter()
        .map(|r| CardData {
            id: r.id,
            title: r.display_title(),
            subtitle: [r.year.clone(), r.category.clone(), r.status.clone()].iter().filter(|s| !s.is_empty()).cloned().collect::<Vec<_>>().join(" · "),
            poster: r.image.clone(),
        })
        .collect()
}

fn to_image(d: &Decoded) -> slint::Image {
    slint::Image::from_rgba8(SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(&d.rgba, d.width, d.height))
}

fn frame_image(f: &VideoFrame) -> slint::Image {
    slint::Image::from_rgba8(SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(&f.rgba, f.width, f.height))
}

fn toast(weak: &Weak<MainWindow>, msg: impl Into<String>) {
    let msg: String = msg.into();
    let shown = msg.clone();
    let _ = weak.upgrade_in_event_loop(move |ui| ui.set_toast(shown.into()));
    let w = weak.clone();
    runtime().spawn(async move {
        tokio::time::sleep(Duration::from_secs(4)).await;
        let _ = w.upgrade_in_event_loop(move |ui| {
            if ui.get_toast().as_str() == msg {
                ui.set_toast("".into());
            }
        });
    });
}

fn busy(weak: &Weak<MainWindow>, on: bool) {
    let _ = weak.upgrade_in_event_loop(move |ui| ui.set_busy(on));
}

fn load_poster(weak: &Weak<MainWindow>, kind: ListKind, idx: usize, id: i64, url: String) {
    let w = weak.clone();
    runtime().spawn(async move {
        if let Ok(img) = loader().fetch_rgba(&url, 360).await {
            let _ = w.upgrade_in_event_loop(move |_ui| {
                let m = models();
                let model = list_model(&m, kind);
                if let Some(mut row) = model.row_data(idx) {
                    if row.id == id as i32 {
                        row.poster = to_image(&img);
                        model.set_row_data(idx, row);
                    }
                }
            });
        }
    });
}

fn push_cards(weak: &Weak<MainWindow>, kind: ListKind, data: Vec<CardData>, replace: bool, more: bool) {
    let w = weak.clone();
    let _ = weak.upgrade_in_event_loop(move |ui| {
        let m = models();
        let model = list_model(&m, kind);
        if replace {
            model.set_vec(Vec::new());
        }
        let start = model.row_count();
        for d in &data {
            model.push(Card { id: d.id as i32, title: d.title.clone().into(), subtitle: d.subtitle.clone().into(), poster: Default::default() });
        }
        match kind {
            ListKind::Home => ui.set_home_more(more),
            ListKind::Search => ui.set_search_more(more),
            ListKind::Bookmarks => ui.set_bookmark_more(more),
            ListKind::Schedule => {}
        }
        ui.set_busy(false);
        for (i, d) in data.iter().enumerate() {
            load_poster(&w, kind, start + i, d.id, d.poster.clone());
        }
    });
}

fn load_list(weak: &Weak<MainWindow>, kind: ListKind, reset: bool) {
    let slot = &PAGES[kind as usize];
    let page = if reset {
        slot.store(0, Ordering::SeqCst);
        0
    } else {
        slot.fetch_add(1, Ordering::SeqCst) + 1
    };
    busy(weak, true);
    let w = weak.clone();
    runtime().spawn(async move {
        let res = match kind {
            ListKind::Home => api().catalog(page).await,
            ListKind::Search => {
                let q = SEARCH_QUERY.lock().clone();
                api().search(&q, page).await
            }
            ListKind::Bookmarks => {
                let st = ListStatus::from_i64(BOOKMARK_STATUS.load(Ordering::SeqCst)).unwrap_or(ListStatus::Watching);
                api().my_list(st, page).await
            }
            ListKind::Schedule => Ok(Vec::new()),
        };
        match res {
            Ok(list) => {
                let more = list.len() >= 10;
                push_cards(&w, kind, cards_from(&list), reset, more);
            }
            Err(e) => {
                if !reset {
                    slot_dec(kind);
                }
                busy(&w, false);
                toast(&w, format!("Не удалось загрузить: {e}"));
            }
        }
    });
}

fn slot_dec(kind: ListKind) {
    let slot = &PAGES[kind as usize];
    let cur = slot.load(Ordering::SeqCst);
    if cur > 0 {
        slot.store(cur - 1, Ordering::SeqCst);
    }
}

fn weekday_index() -> usize {
    // 1970-01-01 — четверг; понедельник = 0.
    (((now_secs() / 86_400) + 3) % 7) as usize
}

fn show_schedule_day(weak: &Weak<MainWindow>, name: Option<String>) {
    let days = SCHEDULE.lock().clone();
    if days.is_empty() {
        return;
    }
    let idx = match &name {
        Some(n) => days.iter().position(|d| &d.day == n).unwrap_or(0),
        None => weekday_index().min(days.len() - 1),
    };
    let day = days[idx].clone();
    let names: Vec<String> = days.iter().map(|d| d.day.clone()).collect();
    let w = weak.clone();
    let _ = weak.upgrade_in_event_loop(move |ui| {
        let m = models();
        m.schedule_days.set_vec(names.iter().map(|n| SharedString::from(n.as_str())).collect::<Vec<_>>());
        ui.set_schedule_day_current(day.day.clone().into());
        m.schedule.set_vec(Vec::new());
        let data = cards_from(&day.items);
        for d in &data {
            m.schedule.push(Card { id: d.id as i32, title: d.title.clone().into(), subtitle: d.subtitle.clone().into(), poster: Default::default() });
        }
        for (i, d) in data.iter().enumerate() {
            load_poster(&w, ListKind::Schedule, i, d.id, d.poster.clone());
        }
    });
}

fn load_schedule(weak: &Weak<MainWindow>) {
    busy(weak, true);
    let w = weak.clone();
    runtime().spawn(async move {
        match api().schedule().await {
            Ok(days) => {
                *SCHEDULE.lock() = days;
                show_schedule_day(&w, None);
            }
            Err(e) => toast(&w, format!("Расписание недоступно: {e}")),
        }
        busy(&w, false);
    });
}

// ───────────────────────── страница релиза ─────────────────────────

fn open_release(weak: &Weak<MainWindow>, id: i64) {
    let w = weak.clone();
    let _ = weak.upgrade_in_event_loop(move |ui| {
        ui.set_page("release".into());
        ui.set_rel_title("".into());
        ui.set_rel_meta("".into());
        ui.set_rel_desc("".into());
        ui.set_rel_poster(Default::default());
        let m = models();
        m.rel_types.set_vec(Vec::new());
        m.rel_sources.set_vec(Vec::new());
        m.rel_episodes.set_vec(Vec::new());
        ui.set_busy(true);
        let _ = w;
    });
    let w = weak.clone();
    runtime().spawn(async move {
        let release = match api().release(id).await {
            Ok(r) => r,
            Err(e) => {
                busy(&w, false);
                toast(&w, format!("Не удалось открыть релиз: {e}"));
                return;
            }
        };
        let rel = release.clone();
        let _ = w.upgrade_in_event_loop(move |ui| {
            ui.set_rel_title(rel.display_title().into());
            let meta = [rel.year.clone(), rel.category.clone(), if rel.episodes_total > 0 { format!("{} эп.", rel.episodes_total) } else { String::new() }, rel.status.clone(), rel.genres.clone()]
                .iter()
                .filter(|s| !s.is_empty())
                .cloned()
                .collect::<Vec<_>>()
                .join(" · ");
            ui.set_rel_meta(meta.into());
            ui.set_rel_desc(rel.description.clone().into());
            ui.set_rel_list(ListStatus::from_i64(rel.list_status).map(|s| s.label()).unwrap_or("—").into());
        });
        let poster_url = release.image.clone();
        let wp = w.clone();
        runtime().spawn(async move {
            if let Ok(img) = loader().fetch_rgba(&poster_url, 600).await {
                let _ = wp.upgrade_in_event_loop(move |ui| ui.set_rel_poster(to_image(&img)));
            }
        });

        let types = api().episode_types(id).await.unwrap_or_default();
        let remembered: Option<Remembered> = if settings::current().remember_source { store().get("remembered", &id.to_string()) } else { None };
        let type_id = remembered
            .as_ref()
            .filter(|r| types.iter().any(|t| t.id == r.type_id))
            .map(|r| r.type_id)
            .or_else(|| types.iter().max_by_key(|t| t.episodes_count).map(|t| t.id))
            .unwrap_or(0);
        *RELEASE.lock() = Some(ReleaseCtx { release, types, sources: vec![], episodes: vec![], type_id, source_id: 0 });
        if type_id != 0 {
            load_type(&w, id, type_id, remembered.map(|r| r.source_id)).await;
        } else {
            publish_release(&w);
            toast(&w, "Для этого релиза нет серий");
        }
        busy(&w, false);
    });
}

async fn load_type(weak: &Weak<MainWindow>, release_id: i64, type_id: i64, preferred_source: Option<i64>) {
    let sources = match api().episode_sources(release_id, type_id).await {
        Ok(s) => s,
        Err(e) => {
            toast(weak, format!("Источники недоступны: {e}"));
            return;
        }
    };
    let source_id = preferred_source.filter(|id| sources.iter().any(|s| s.id == *id)).or_else(|| sources.first().map(|s| s.id)).unwrap_or(0);
    {
        let mut g = RELEASE.lock();
        if let Some(c) = g.as_mut() {
            if c.release.id != release_id {
                return;
            }
            c.type_id = type_id;
            c.sources = sources;
            c.source_id = source_id;
            c.episodes.clear();
        }
    }
    if source_id != 0 {
        load_source(weak, release_id, type_id, source_id).await;
    } else {
        publish_release(weak);
    }
}

async fn load_source(weak: &Weak<MainWindow>, release_id: i64, type_id: i64, source_id: i64) {
    let episodes = api().episodes(release_id, type_id, source_id).await.unwrap_or_else(|e| {
        toast(weak, format!("Серии недоступны: {e}"));
        Vec::new()
    });
    {
        let mut g = RELEASE.lock();
        if let Some(c) = g.as_mut() {
            if c.release.id != release_id {
                return;
            }
            c.source_id = source_id;
            c.episodes = episodes;
            if settings::current().remember_source {
                let tn = c.types.iter().find(|t| t.id == c.type_id).map(|t| t.name.clone()).unwrap_or_default();
                let sn = c.sources.iter().find(|s| s.id == source_id).map(|s| s.name.clone()).unwrap_or_default();
                store().set("remembered", &release_id.to_string(), &Remembered { type_id, type_name: tn, source_id, source_name: sn });
            }
        }
    }
    publish_release(weak);
}

fn publish_release(weak: &Weak<MainWindow>) {
    let snap = RELEASE.lock().as_ref().map(|c| (c.release.clone(), c.types.clone(), c.sources.clone(), c.episodes.clone(), c.type_id, c.source_id));
    let Some((rel, types, sources, eps, type_id, source_id)) = snap else { return };
    let rows: Vec<(i64, String, bool, bool)> = eps
        .iter()
        .map(|e| {
            let name = if e.name.is_empty() { format!("Серия {}", e.position) } else { e.name.clone() };
            let dl = downloads::get(&downloads::entry_id(rel.id, source_id, e.position)).map(|d| d.status == downloads::DlStatus::Done).unwrap_or(false);
            (e.position, name, e.is_watched, dl)
        })
        .collect();
    let _ = weak.upgrade_in_event_loop(move |ui| {
        let m = models();
        m.rel_types.set_vec(types.iter().map(|t| ChoiceRow { id: t.id as i32, name: t.name.clone().into() }).collect::<Vec<_>>());
        m.rel_sources.set_vec(sources.iter().map(|s| ChoiceRow { id: s.id as i32, name: s.name.clone().into() }).collect::<Vec<_>>());
        m.rel_episodes.set_vec(
            rows.iter().map(|(p, n, w, d)| EpisodeRow { position: *p as i32, name: n.clone().into(), watched: *w, downloaded: *d }).collect::<Vec<_>>(),
        );
        ui.set_rel_type_name(types.iter().find(|t| t.id == type_id).map(|t| t.name.clone()).unwrap_or_default().into());
        ui.set_rel_source_name(sources.iter().find(|s| s.id == source_id).map(|s| s.name.clone()).unwrap_or_default().into());
    });
}

fn episode_ctx(position: i64) -> Option<EpisodeCtx> {
    let g = RELEASE.lock();
    let c = g.as_ref()?;
    let name = c.episodes.iter().find(|e| e.position == position).map(|e| e.name.clone()).unwrap_or_default();
    Some(EpisodeCtx { release: c.release.clone(), type_id: c.type_id, source_id: c.source_id, position, episode_name: name, episodes: c.episodes.clone() })
}

// ───────────────────────── воспроизведение ─────────────────────────

fn position_key(ctx: &EpisodeCtx) -> String {
    format!("{}-{}-{}", ctx.release.id, ctx.source_id, ctx.position)
}

fn local_stream(entry: &downloads::DownloadEntry) -> Stream {
    Stream { url: entry.path.clone(), quality: "local".into(), kind: StreamKind::detect(&entry.path), headers: Default::default() }
}

async fn prepare(ctx: EpisodeCtx) -> Result<PlayJob, AniError> {
    let s = settings::current();
    let id = downloads::entry_id(ctx.release.id, ctx.source_id, ctx.position);
    let title = format!("{} — {}", ctx.release.display_title(), if ctx.episode_name.is_empty() { format!("серия {}", ctx.position) } else { ctx.episode_name.clone() });

    let local = downloads::get(&id).filter(|e| e.status == downloads::DlStatus::Done && std::path::Path::new(&e.path).exists());
    let (streams_list, subtitles, mut markers) = if let Some(entry) = local {
        (vec![local_stream(&entry)], Vec::new(), Markers::default())
    } else {
        let target = api().episode_target(ctx.release.id, ctx.source_id, ctx.position).await?;
        let resolved = Registry::standard().resolve(&target).await?;
        log::info!("источник: {} ({} потоков)\n{}", resolved.adapter, resolved.streams.len(), resolved.detail);
        (resolved.streams, resolved.subtitles, resolved.markers)
    };
    if s.aniskip_enabled {
        match aniskip::markers_for(&ctx.release, ctx.position, &ctx.episode_name).await {
            Ok(Some(m)) => markers = markers.merged(m),
            Ok(None) => {}
            Err(e) => log::info!("AniSkip: {e}"),
        }
    }
    let index = streams::pick_quality(&streams_list, &s.preferred_quality)
        .and_then(|p| streams_list.iter().position(|x| x.url == p.url))
        .unwrap_or(0);
    let start = if s.remember_position { store().get::<f64>("positions", &position_key(&ctx)).unwrap_or(0.0) } else { 0.0 };
    Ok(PlayJob { ctx, title, streams: streams_list, index, subtitles, markers, start })
}

fn play_episode(weak: &Weak<MainWindow>, ctx: EpisodeCtx) {
    busy(weak, true);
    let w = weak.clone();
    runtime().spawn(async move {
        match prepare(ctx).await {
            Ok(job) => {
                let s = settings::current();
                if s.player != PlayerKind::Internal && job.streams[job.index].quality != "local" {
                    match external::open_in(s.player, &job.streams[job.index]) {
                        Ok(()) => toast(&w, format!("Открыто в {}", s.player.label())),
                        Err(e) => toast(&w, format!("Внешний плеер: {e}")),
                    }
                    busy(&w, false);
                    return;
                }
                let _ = w.upgrade_in_event_loop(move |ui| {
                    ui.set_busy(false);
                    start_job(&ui, job);
                });
            }
            Err(e) => {
                busy(&w, false);
                toast(&w, format!("Не удалось запустить: {e}"));
            }
        }
    });
}

struct PlayerCtl {
    backend: Box<dyn PlayerBackend>,
    skip: SkipController,
    streams: Vec<Stream>,
    index: usize,
    ctx: Option<EpisodeCtx>,
    subs: Vec<SubtitleRef>,
    track: Option<SubtitleTrack>,
    skip_target: Option<f64>,
    last_save: Instant,
    marked: bool,
    ended_handled: bool,
}

fn start_job(ui: &MainWindow, job: PlayJob) {
    let s = settings::current();
    let weak = ui.as_weak();
    let ok = PLAYER.with(|p| {
        let mut g = p.borrow_mut();
        if g.is_none() {
            match player::create_backend() {
                Ok(b) => {
                    *g = Some(PlayerCtl {
                        backend: b,
                        skip: SkipController::default(),
                        streams: vec![],
                        index: 0,
                        ctx: None,
                        subs: vec![],
                        track: None,
                        skip_target: None,
                        last_save: Instant::now(),
                        marked: false,
                        ended_handled: false,
                    })
                }
                Err(e) => {
                    ui.set_toast(format!("Встроенный плеер недоступен: {e}. Выберите внешний плеер в настройках.").into());
                    return false;
                }
            }
        }
        let c = g.as_mut().unwrap();
        let stream = job.streams[job.index].clone();
        if let Err(e) = c.backend.load(&MediaSource { url: stream.url.clone(), headers: stream.headers.clone(), start: job.start }) {
            ui.set_toast(format!("Ошибка запуска: {e}").into());
            return false;
        }
        c.backend.set_rate(s.default_speed);
        c.skip = SkipController::new(job.markers.clone(), s.aniskip_auto_skip);
        c.streams = job.streams.clone();
        c.index = job.index;
        c.ctx = Some(job.ctx.clone());
        c.subs = job.subtitles.clone();
        c.track = None;
        c.skip_target = None;
        c.last_save = Instant::now();
        c.marked = false;
        c.ended_handled = false;
        true
    });
    if !ok {
        return;
    }
    let m = models();
    m.quality.set_vec(job.streams.iter().map(|x| SharedString::from(x.quality.as_str())).collect::<Vec<_>>());
    let mut subs: Vec<SharedString> = vec!["Выкл".into()];
    subs.extend(job.subtitles.iter().map(|x| SharedString::from(x.label.as_str())));
    m.subtitles.set_vec(subs);
    ui.set_quality_current(job.streams[job.index].quality.clone().into());
    ui.set_subtitle_current("Выкл".into());
    ui.set_speed_current(format!("{}x", s.default_speed).into());
    ui.set_player_title(job.title.clone().into());
    ui.set_player_error("".into());
    ui.set_subtitle_text("".into());
    ui.set_skip_visible(false);
    ui.set_position(0.0);
    ui.set_duration(0.0);
    ui.set_paused(false);
    ui.set_video_frame(Default::default());
    ui.set_player_open(true);

    // запомненная дорожка субтитров
    if let Some(label) = store().get::<String>("app", "subtitle_label") {
        if job.subtitles.iter().any(|x| x.label == label) {
            select_subtitle(&weak, &label);
        }
    }
}

fn select_subtitle(weak: &Weak<MainWindow>, label: &str) {
    let label = label.to_string();
    if label == "Выкл" {
        store().remove("app", "subtitle_label");
        PLAYER.with(|p| {
            if let Some(c) = p.borrow_mut().as_mut() {
                c.track = None;
            }
        });
        let _ = weak.upgrade_in_event_loop(|ui| ui.set_subtitle_current("Выкл".into()));
        return;
    }
    let sub = PLAYER.with(|p| p.borrow().as_ref().and_then(|c| c.subs.iter().find(|s| s.label == label).cloned()));
    let Some(sub) = sub else { return };
    store().set("app", "subtitle_label", &label);
    let w = weak.clone();
    runtime().spawn(async move {
        match SubtitleTrack::load(&sub).await {
            Ok(track) => {
                let label = sub.label.clone();
                let _ = w.upgrade_in_event_loop(move |ui| {
                    PLAYER.with(|p| {
                        if let Some(c) = p.borrow_mut().as_mut() {
                            c.track = Some(track);
                        }
                    });
                    ui.set_subtitle_current(label.into());
                });
            }
            Err(e) => toast(&w, format!("Субтитры: {e}")),
        }
    });
}

enum After {
    Nothing,
    Next,
    MarkWatched(EpisodeCtx),
}

fn tick(ui: &MainWindow) {
    if !ui.get_player_open() {
        return;
    }
    let s = settings::current();
    let mut after = After::Nothing;
    PLAYER.with(|p| {
        let mut g = p.borrow_mut();
        let Some(c) = g.as_mut() else { return };
        let st = c.backend.state();
        ui.set_position(st.position as f32);
        ui.set_duration(st.duration as f32);
        ui.set_pos_text(fmt_time(st.position).into());
        ui.set_dur_text(fmt_time(st.duration).into());
        ui.set_buffering(st.buffering);
        if let Some(e) = &st.error {
            ui.set_player_error(e.clone().into());
        }
        ui.set_subtitle_text(c.track.as_ref().and_then(|t| t.text_at(st.position)).unwrap_or_default().into());

        match c.skip.on_tick(st.position) {
            SkipAction::Auto(_, end) => {
                c.backend.seek(end);
                ui.set_skip_visible(false);
                c.skip_target = None;
            }
            SkipAction::Offer(kind, end) => {
                ui.set_skip_visible(true);
                ui.set_skip_label(kind.label().into());
                c.skip_target = Some(end);
            }
            SkipAction::None => {
                ui.set_skip_visible(false);
                c.skip_target = None;
            }
        }

        if let Some(ctx) = &c.ctx {
            if st.duration > 30.0 && c.last_save.elapsed() > Duration::from_secs(5) && !st.ended {
                c.last_save = Instant::now();
                if s.remember_position {
                    store().set("positions", &position_key(ctx), &st.position);
                }
            }
            if !c.marked && st.duration > 30.0 && st.position > st.duration * 0.85 {
                c.marked = true;
                after = After::MarkWatched(ctx.clone());
            }
            if st.ended && !c.ended_handled {
                c.ended_handled = true;
                store().remove("positions", &position_key(ctx));
                if !c.marked {
                    c.marked = true;
                    after = After::MarkWatched(ctx.clone());
                } else if s.auto_next_video {
                    after = After::Next;
                }
            }
        }
    });
    match after {
        After::Nothing => {}
        After::MarkWatched(ctx) => {
            mark_watched(&ui.as_weak(), ctx);
            // конец серии: если автопереход включён — дальше при следующем тике
            let ended = PLAYER.with(|p| p.borrow().as_ref().map(|c| c.ended_handled).unwrap_or(false));
            if ended && s.auto_next_video {
                play_next(&ui.as_weak());
            }
        }
        After::Next => play_next(&ui.as_weak()),
    }
}

/// Частый опрос кадров; состояние плеера обновляется отдельным, более редким таймером.
fn tick_frame(ui: &MainWindow) {
    if !ui.get_player_open() {
        return;
    }
    PLAYER.with(|p| {
        if let Some(c) = p.borrow_mut().as_mut() {
            if let Some(f) = c.backend.poll_frame() {
                ui.set_video_frame(frame_image(&f));
            }
        }
    });
}

fn mark_watched(weak: &Weak<MainWindow>, ctx: EpisodeCtx) {
    let w = weak.clone();
    runtime().spawn(async move {
        if api().is_authorized() {
            if let Err(e) = api().mark_watched(ctx.release.id, ctx.source_id, ctx.position).await {
                log::warn!("не удалось отметить серию просмотренной: {e}");
            }
        }
        {
            let mut g = RELEASE.lock();
            if let Some(c) = g.as_mut() {
                if c.release.id == ctx.release.id {
                    if let Some(e) = c.episodes.iter_mut().find(|e| e.position == ctx.position) {
                        e.is_watched = true;
                    }
                }
            }
        }
        publish_release(&w);
    });
}

fn play_next(weak: &Weak<MainWindow>) {
    let ctx = PLAYER.with(|p| p.borrow().as_ref().and_then(|c| c.ctx.clone()));
    let Some(ctx) = ctx else { return };
    let mut eps = ctx.episodes.clone();
    eps.sort_by_key(|e| e.position);
    let Some(next) = eps.iter().find(|e| e.position > ctx.position) else {
        toast(weak, "Это последняя серия");
        return;
    };
    let mut nctx = ctx.clone();
    nctx.position = next.position;
    nctx.episode_name = next.name.clone();
    play_episode(weak, nctx);
}

fn with_player<R>(f: impl FnOnce(&mut PlayerCtl) -> R) -> Option<R> {
    PLAYER.with(|p| p.borrow_mut().as_mut().map(f))
}

fn close_player(ui: &MainWindow) {
    let s = settings::current();
    with_player(|c| {
        let st = c.backend.state();
        if let Some(ctx) = &c.ctx {
            if s.remember_position && st.duration > 30.0 && st.position < st.duration - 60.0 {
                store().set("positions", &position_key(ctx), &st.position);
            }
        }
        c.backend.stop();
    });
    ui.set_player_open(false);
    ui.set_video_frame(Default::default());
    publish_release(&ui.as_weak());
}

// ───────────────────────── загрузки ─────────────────────────

fn refresh_downloads(weak: &Weak<MainWindow>) {
    let groups = downloads::grouped();
    let _ = weak.upgrade_in_event_loop(move |_ui| {
        let mut rows = Vec::new();
        for (title, items) in groups {
            rows.push(DownloadRow { id: "".into(), title: title.into(), subtitle: "".into(), progress: 0.0, status: "group".into() });
            for e in items {
                let status = match e.status {
                    downloads::DlStatus::Queued => "в очереди".to_string(),
                    downloads::DlStatus::Running => format!("загрузка {}%", (e.progress * 100.0) as i32),
                    downloads::DlStatus::Done => format!("готово · {:.1} МБ", e.bytes as f64 / 1_048_576.0),
                    downloads::DlStatus::Failed => format!("ошибка: {} · нажмите, чтобы повторить", e.error),
                    downloads::DlStatus::Cancelled => "отменено".to_string(),
                };
                let name = if e.episode_title.is_empty() { format!("Серия {}", e.position) } else { e.episode_title.clone() };
                rows.push(DownloadRow { id: e.id.clone().into(), title: name.into(), subtitle: status.into(), progress: e.progress as f32, status: "item".into() });
            }
        }
        models().downloads.set_vec(rows);
    });
}

fn download_episode(weak: &Weak<MainWindow>, ctx: EpisodeCtx) {
    let id = downloads::entry_id(ctx.release.id, ctx.source_id, ctx.position);
    if let Some(e) = downloads::get(&id) {
        match e.status {
            downloads::DlStatus::Done => {
                toast(weak, "Серия уже загружена");
                return;
            }
            downloads::DlStatus::Queued | downloads::DlStatus::Running => {
                toast(weak, "Серия уже загружается — прогресс на вкладке «Загрузки»");
                return;
            }
            _ => {}
        }
    }

    busy(weak, true);
    let w = weak.clone();
    runtime().spawn(async move {
        let result: Result<(), AniError> = async {
            let target = api().episode_target(ctx.release.id, ctx.source_id, ctx.position).await?;
            let resolved = Registry::standard().resolve(&target).await?;
            let s = settings::current();
            let stream = streams::pick_quality(&resolved.streams, &s.preferred_quality).cloned().ok_or_else(|| AniError::NotFound("нет потоков".into()))?;
            let wd = w.clone();
            downloads::start(
                downloads::Request {
                    release_id: ctx.release.id,
                    release_title: ctx.release.display_title(),
                    episode_title: ctx.episode_name.clone(),
                    position: ctx.position,
                    source_id: ctx.source_id,
                    stream,
                },
                Arc::new(move |e: downloads::DownloadEntry| {
                    refresh_downloads(&wd);
                    if e.status == downloads::DlStatus::Done {
                        publish_release(&wd);
                    }
                }),
            );
            Ok(())
        }
        .await;
        busy(&w, false);
        match result {
            Ok(()) => toast(&w, "Загрузка добавлена"),
            Err(e) => toast(&w, format!("Не удалось начать загрузку: {e}")),
        }
    });
}

// ───────────────────────── настройки ─────────────────────────

fn theme_label(t: ThemeKind) -> &'static str {
    match t {
        ThemeKind::Light => "Светлая",
        ThemeKind::Dark => "Тёмная",
        ThemeKind::System => "Системная",
    }
}

fn settings_to_data(s: &Settings) -> SettingsData {
    SettingsData {
        theme: theme_label(s.theme).into(),
        accent: s.accent_color.clone().into(),
        display_style: if s.display_style == DisplayStyle::Table { "Таблица" } else { "Карточки" }.into(),
        player: s.player.label().into(),
        quality: s.preferred_quality.clone().into(),
        skip_seconds: s.default_skip_seconds.to_string().into(),
        auto_next: s.auto_next_video,
        remember_source: s.remember_source,
        remember_position: s.remember_position,
        aniskip: s.aniskip_enabled,
        aniskip_auto: s.aniskip_auto_skip,
        image_mode: s.image_mode.label().into(),
        image_proxy: s.image_proxy_template.clone().into(),
        api_connection: match s.api_connection {
            ApiConnection::Auto => "Auto",
            ApiConnection::Primary => "Primary",
            ApiConnection::Alternative => "Alternative",
        }
        .into(),
        shiki_client_id: s.shikimori_client_id.clone().into(),
        shiki_client_secret: s.shikimori_client_secret.clone().into(),
        shiki_sync_progress: s.shikimori_sync_progress,
        shiki_nick: s.shikimori_last_import_nick.clone().into(),
        notify_new_episodes: s.notify_new_episodes,
        check_updates: s.check_updates_on_start,
    }
}

fn apply_data(d: &SettingsData) {
    settings::update(|s| {
        s.theme = match d.theme.as_str() {
            "Светлая" => ThemeKind::Light,
            "Системная" => ThemeKind::System,
            _ => ThemeKind::Dark,
        };
        s.accent_color = d.accent.to_string();
        s.display_style = if d.display_style.as_str() == "Таблица" { DisplayStyle::Table } else { DisplayStyle::Cards };
        s.player = PlayerKind::from_label(d.player.as_str());
        s.preferred_quality = d.quality.to_string();
        if let Ok(n) = d.skip_seconds.trim().parse::<u32>() {
            s.default_skip_seconds = n.clamp(5, 600);
        }
        s.auto_next_video = d.auto_next;
        s.remember_source = d.remember_source;
        s.remember_position = d.remember_position;
        s.aniskip_enabled = d.aniskip;
        s.aniskip_auto_skip = d.aniskip_auto;
        s.image_mode = ImageMode::from_label(d.image_mode.as_str());
        s.image_proxy_template = d.image_proxy.to_string();
        s.api_connection = match d.api_connection.as_str() {
            "Primary" => ApiConnection::Primary,
            "Alternative" => ApiConnection::Alternative,
            _ => ApiConnection::Auto,
        };
        s.shikimori_client_id = d.shiki_client_id.trim().to_string();
        s.shikimori_client_secret = d.shiki_client_secret.trim().to_string();
        s.shikimori_sync_progress = d.shiki_sync_progress;
        s.shikimori_last_import_nick = d.shiki_nick.trim().to_string();
        s.notify_new_episodes = d.notify_new_episodes;
        s.check_updates_on_start = d.check_updates;
    });
}

pub fn parse_hex_color(s: &str) -> Option<(u8, u8, u8)> {
    let h = s.trim().trim_start_matches('#');
    if h.len() != 6 {
        return None;
    }
    let v = u32::from_str_radix(h, 16).ok()?;
    Some(((v >> 16) as u8, (v >> 8) as u8, v as u8))
}

fn apply_theme(ui: &MainWindow) {
    let s = settings::current();
    let theme = ui.global::<Theme>();
    theme.set_dark(s.theme != ThemeKind::Light);
    if let Some((r, g, b)) = parse_hex_color(&s.accent_color) {
        theme.set_accent(slint::Color::from_rgb_u8(r, g, b));
    }
}

fn refresh_settings_info(ui: &MainWindow) {
    let mb = images::disk_cache_size() as f64 / 1_048_576.0;
    let dl = downloads::total_bytes() as f64 / 1_048_576.0;
    ui.set_cache_text(format!("Кэш изображений: {mb:.1} МБ · загрузки: {dl:.1} МБ").into());
    ui.set_version_text(format!("AniLot {}", updates::release_name()).into());
    ui.set_logged_in(api().is_authorized());
    let status = match shiki::account() {
        Some(a) if shiki::is_authorized() => {
            let last = sync::last_sync_secs().map(|t| format!(" · последняя синхронизация: {} мин. назад", now_secs().saturating_sub(t) / 60)).unwrap_or_default();
            format!("Подключено: {}{last}", a.nickname)
        }
        _ => "Аккаунт Shikimori не подключён. Для экспорта создайте приложение на shikimori.io/oauth/applications и укажите Client ID / Secret.".to_string(),
    };
    ui.set_shiki_status(status.into());
}

// ───────────────────────── запуск ─────────────────────────

pub fn run() -> Result<(), slint::PlatformError> {
    let _ = env_logger::try_init();
    let ui = MainWindow::new()?;
    let m = Models {
        home: Rc::new(VecModel::default()),
        search: Rc::new(VecModel::default()),
        schedule: Rc::new(VecModel::default()),
        bookmarks: Rc::new(VecModel::default()),
        downloads: Rc::new(VecModel::default()),
        rel_types: Rc::new(VecModel::default()),
        rel_sources: Rc::new(VecModel::default()),
        rel_episodes: Rc::new(VecModel::default()),
        schedule_days: Rc::new(VecModel::default()),
        quality: Rc::new(VecModel::default()),
        subtitles: Rc::new(VecModel::default()),
    };
    ui.set_home_cards(ModelRc::from(m.home.clone()));
    ui.set_search_cards(ModelRc::from(m.search.clone()));
    ui.set_schedule_cards(ModelRc::from(m.schedule.clone()));
    ui.set_bookmark_cards(ModelRc::from(m.bookmarks.clone()));
    ui.set_downloads(ModelRc::from(m.downloads.clone()));
    ui.set_rel_types(ModelRc::from(m.rel_types.clone()));
    ui.set_rel_sources(ModelRc::from(m.rel_sources.clone()));
    ui.set_rel_episodes(ModelRc::from(m.rel_episodes.clone()));
    ui.set_schedule_days(ModelRc::from(m.schedule_days.clone()));
    ui.set_quality_list(ModelRc::from(m.quality.clone()));
    ui.set_subtitle_list(ModelRc::from(m.subtitles.clone()));
    MODELS.with(|slot| *slot.borrow_mut() = Some(m));

    ui.set_settings(settings_to_data(&settings::current()));
    apply_theme(&ui);
    refresh_settings_info(&ui);

    let w = ui.as_weak();
    ui.on_navigate({
        let w = w.clone();
        move |page| {
            let Some(ui) = w.upgrade() else { return };
            ui.set_page(page.clone());
            match page.as_str() {
                "home" => {
                    if models().home.row_count() == 0 {
                        load_list(&w, ListKind::Home, true);
                    }
                }
                "schedule" => {
                    if SCHEDULE.lock().is_empty() {
                        load_schedule(&w);
                    }
                }
                "bookmarks" => load_list(&w, ListKind::Bookmarks, true),
                "downloads" => refresh_downloads(&w),
                "settings" => refresh_settings_info(&ui),
                _ => {}
            }
        }
    });
    ui.on_open_release({
        let w = w.clone();
        move |id| open_release(&w, id as i64)
    });
    ui.on_close_release({
        let w = w.clone();
        move || {
            if let Some(ui) = w.upgrade() {
                ui.set_page("home".into());
            }
        }
    });
    ui.on_search({
        let w = w.clone();
        move |q| {
            *SEARCH_QUERY.lock() = q.to_string();
            load_list(&w, ListKind::Search, true);
        }
    });
    ui.on_load_more({
        let w = w.clone();
        move |kind| match kind.as_str() {
            "home" => load_list(&w, ListKind::Home, false),
            "search" => load_list(&w, ListKind::Search, false),
            "bookmarks" => load_list(&w, ListKind::Bookmarks, false),
            _ => {}
        }
    });
    ui.on_pick_bookmark_status({
        let w = w.clone();
        move |st| {
            BOOKMARK_STATUS.store(st as i64, Ordering::SeqCst);
            if let Some(ui) = w.upgrade() {
                ui.set_bookmark_status(st);
            }
            load_list(&w, ListKind::Bookmarks, true);
        }
    });
    ui.on_pick_schedule_day({
        let w = w.clone();
        move |name| show_schedule_day(&w, Some(name.to_string()))
    });

    // ── авторизация ──
    ui.on_login({
        let w = w.clone();
        move |user, pass| {
            busy(&w, true);
            let w = w.clone();
            let (user, pass) = (user.to_string(), pass.to_string());
            runtime().spawn(async move {
                match api().sign_in(&user, &pass).await {
                    Ok(_) => {
                        let _ = w.upgrade_in_event_loop(|ui| {
                            ui.set_logged_in(true);
                            ui.set_page("home".into());
                        });
                        busy(&w, false);
                        let w2 = w.clone();
                        let _ = w.upgrade_in_event_loop(move |_| load_list(&w2, ListKind::Home, true));
                    }
                    Err(e) => {
                        busy(&w, false);
                        toast(&w, format!("Не удалось войти: {e}"));
                    }
                }
            });
        }
    });
    ui.on_logout({
        let w = w.clone();
        move || {
            api().sign_out();
            if let Some(ui) = w.upgrade() {
                ui.set_logged_in(false);
                ui.set_page("login".into());
            }
        }
    });

    // ── страница релиза ──
    ui.on_pick_type({
        let w = w.clone();
        move |id| {
            let rid = RELEASE.lock().as_ref().map(|c| c.release.id).unwrap_or(0);
            if rid == 0 {
                return;
            }
            busy(&w, true);
            let w = w.clone();
            runtime().spawn(async move {
                load_type(&w, rid, id as i64, None).await;
                busy(&w, false);
            });
        }
    });
    ui.on_pick_source({
        let w = w.clone();
        move |id| {
            let (rid, tid) = RELEASE.lock().as_ref().map(|c| (c.release.id, c.type_id)).unwrap_or((0, 0));
            if rid == 0 {
                return;
            }
            busy(&w, true);
            let w = w.clone();
            runtime().spawn(async move {
                load_source(&w, rid, tid, id as i64).await;
                busy(&w, false);
            });
        }
    });
    ui.on_play_episode({
        let w = w.clone();
        move |pos| {
            if let Some(ctx) = episode_ctx(pos as i64) {
                play_episode(&w, ctx);
            }
        }
    });
    ui.on_download_episode({
        let w = w.clone();
        move |pos| {
            if let Some(ctx) = episode_ctx(pos as i64) {
                download_episode(&w, ctx);
            }
        }
    });
    ui.on_set_list_status({
        let w = w.clone();
        move |st| {
            let Some(status) = ListStatus::from_i64(st as i64) else { return };
            let rid = RELEASE.lock().as_ref().map(|c| c.release.id).unwrap_or(0);
            if rid == 0 {
                return;
            }
            let w = w.clone();
            runtime().spawn(async move {
                match api().add_to_list(status, rid).await {
                    Ok(()) => {
                        let label = status.label();
                        let _ = w.upgrade_in_event_loop(move |ui| ui.set_rel_list(label.into()));
                        toast(&w, format!("Добавлено в «{label}»"));
                    }
                    Err(e) => toast(&w, format!("Не удалось изменить список: {e}")),
                }
            });
        }
    });

    // ── плеер ──
    ui.on_player_toggle({
        let w = w.clone();
        move || {
            let Some(ui) = w.upgrade() else { return };
            let paused = ui.get_paused();
            with_player(|c| if paused { c.backend.play() } else { c.backend.pause() });
            ui.set_paused(!paused);
        }
    });
    ui.on_player_seek(|v| {
        with_player(|c| {
            c.skip.on_seek_back(v as f64);
            c.backend.seek(v as f64);
        });
    });
    ui.on_player_seek_rel({
        let w = w.clone();
        move |d| {
            let Some(ui) = w.upgrade() else { return };
            let delta = if d == 0.0 { settings::current().default_skip_seconds as f64 } else { d as f64 };
            let target = (ui.get_position() as f64 + delta).max(0.0);
            let dur = ui.get_duration() as f64;
            with_player(|c| {
                if delta < 0.0 {
                    c.skip.on_seek_back(target);
                }
                c.backend.seek(if dur > 0.0 { target.min(dur) } else { target });
            });
        }
    });
    ui.on_player_speed({
        let w = w.clone();
        move |label| {
            let rate: f64 = label.trim_end_matches('x').parse().unwrap_or(1.0);
            with_player(|c| c.backend.set_rate(rate));
            if let Some(ui) = w.upgrade() {
                ui.set_speed_current(label);
            }
        }
    });
    ui.on_player_quality({
        let w = w.clone();
        move |q| {
            let Some(ui) = w.upgrade() else { return };
            let pos = ui.get_position() as f64;
            let res = with_player(|c| {
                let idx = c.streams.iter().position(|s| s.quality == q.as_str())?;
                let st = c.streams[idx].clone();
                c.backend.load(&MediaSource { url: st.url, headers: st.headers, start: pos }).ok()?;
                c.index = idx;
                Some(())
            });
            if res.flatten().is_some() {
                ui.set_quality_current(q);
                ui.set_player_error("".into());
            }
        }
    });
    ui.on_player_subtitle({
        let w = w.clone();
        move |label| select_subtitle(&w, label.as_str())
    });
    ui.on_player_skip(|| {
        with_player(|c| {
            if let Some(end) = c.skip_target {
                c.backend.seek(end);
            }
        });
    });
    ui.on_player_next({
        let w = w.clone();
        move || play_next(&w)
    });
    ui.on_player_close({
        let w = w.clone();
        move || {
            if let Some(ui) = w.upgrade() {
                close_player(&ui);
            }
        }
    });
    ui.on_player_external({
        let w = w.clone();
        move |name| {
            let kind = PlayerKind::from_label(name.as_str());
            let stream = with_player(|c| {
                c.backend.pause();
                c.streams.get(c.index).cloned()
            })
            .flatten();
            match stream {
                Some(s) => match external::open_in(kind, &s) {
                    Ok(()) => toast(&w, format!("Открыто в {}", kind.label())),
                    Err(e) => toast(&w, format!("{}: {e}", kind.label())),
                },
                None => toast(&w, "Нет активного потока"),
            }
        }
    });
    ui.on_player_share({
        let w = w.clone();
        move || {
            let url = with_player(|c| c.streams.get(c.index).map(|s| s.url.clone())).flatten();
            match url {
                Some(u) => match external::share_link(&u) {
                    Ok(()) => toast(&w, "Ссылка скопирована"),
                    Err(e) => toast(&w, format!("Не удалось поделиться: {e}")),
                },
                None => toast(&w, "Нет активного потока"),
            }
        }
    });

    // ── загрузки ──
    ui.on_download_open({
        let w = w.clone();
        move |id| {
            let Some(entry) = downloads::get(id.as_str()) else { return };
            let ctx = EpisodeCtx {
                release: Release { id: entry.release_id, title_ru: entry.release_title.clone(), ..Default::default() },
                type_id: 0,
                source_id: entry.source_id,
                position: entry.position,
                episode_name: entry.episode_title.clone(),
                episodes: vec![],
            };
            match entry.status {
                downloads::DlStatus::Done => play_episode(&w, ctx),
                // Сбойную или отменённую загрузку можно перезапустить касанием: частично скачанное докачается.
                downloads::DlStatus::Failed | downloads::DlStatus::Cancelled => download_episode(&w, ctx),
                downloads::DlStatus::Queued | downloads::DlStatus::Running => toast(&w, "Серия ещё загружается"),
            }
        }
    });
    ui.on_download_remove({
        let w = w.clone();
        move |id| {
            downloads::remove(id.as_str());
            refresh_downloads(&w);
            publish_release(&w);
        }
    });

    // ── настройки ──
    ui.on_settings_changed({
        let w = w.clone();
        move |d| {
            apply_data(&d);
            if let Some(ui) = w.upgrade() {
                apply_theme(&ui);
            }
        }
    });
    ui.on_clear_cache({
        let w = w.clone();
        move || {
            images::clear_cache();
            if let Some(ui) = w.upgrade() {
                refresh_settings_info(&ui);
            }
            toast(&w, "Кэш изображений очищен");
        }
    });
    ui.on_check_updates({
        let w = w.clone();
        move || check_updates(&w, true)
    });
    ui.on_open_link({
        let w = w.clone();
        move |url| {
            if let Err(e) = external::open_url(url.as_str()) {
                toast(&w, format!("Не удалось открыть ссылку: {e}"));
            }
        }
    });

    // ── Shikimori ──
    ui.on_shiki_connect({
        let w = w.clone();
        move || {
            let s = settings::current();
            if s.shikimori_client_id.is_empty() || s.shikimori_client_secret.is_empty() {
                toast(&w, "Сначала укажите Client ID и Client Secret приложения Shikimori");
                return;
            }
            let w = w.clone();
            runtime().spawn(async move {
                #[cfg(not(any(target_os = "android", target_os = "ios")))]
                let result = shiki::loopback_authorize().await;
                #[cfg(any(target_os = "android", target_os = "ios"))]
                let result: Result<shiki::Account, AniError> = {
                    let _ = external::open_url(&shiki::authorize_url(shiki::REDIRECT_OOB));
                    Err(AniError::Unsupported("скопируйте код со страницы Shikimori и вставьте его в поле «Код авторизации»".into()))
                };
                match result {
                    Ok(a) => toast(&w, format!("Shikimori: подключён {}", a.nickname)),
                    Err(e) => toast(&w, format!("Shikimori: {e}")),
                }
                let _ = w.upgrade_in_event_loop(|ui| refresh_settings_info(&ui));
            });
        }
    });
    ui.on_shiki_code({
        let w = w.clone();
        move |code| {
            let code = code.to_string();
            let w = w.clone();
            runtime().spawn(async move {
                match shiki::exchange_code(&code, shiki::REDIRECT_OOB).await {
                    Ok(a) => toast(&w, format!("Shikimori: подключён {}", a.nickname)),
                    Err(e) => toast(&w, format!("Shikimori: {e}")),
                }
                let _ = w.upgrade_in_event_loop(|ui| refresh_settings_info(&ui));
            });
        }
    });
    ui.on_shiki_disconnect({
        let w = w.clone();
        move || {
            shiki::sign_out();
            if let Some(ui) = w.upgrade() {
                refresh_settings_info(&ui);
            }
        }
    });
    ui.on_shiki_import({
        let w = w.clone();
        move |nick| run_sync(&w, Some(nick.to_string()))
    });
    ui.on_shiki_export({
        let w = w.clone();
        move || run_sync(&w, None)
    });
    ui.on_shiki_cancel(|| sync::cancel());

    // Состояние плеера опрашиваем реже; кадры обновляются отдельным быстрым таймером.
    {
        let w = w.clone();
        TIMER.with(|t| {
            t.start(TimerMode::Repeated, Duration::from_millis(100), move || {
                if let Some(ui) = w.upgrade() {
                    tick(&ui);
                }
            })
        });
    }
    {
        let w = w.clone();
        let frame_ms: u64 = if cfg!(any(target_os = "android", target_os = "ios")) { 16 } else { 8 };
        FRAME_TIMER.with(|t| {
            t.start(TimerMode::Repeated, Duration::from_millis(frame_ms), move || {
                if let Some(ui) = w.upgrade() {
                    tick_frame(&ui);
                }
            })
        });
    }

    // загрузки, прерванные закрытием приложения, помечаются ошибкой и могут быть докачаны
    downloads::recover_interrupted();
    refresh_downloads(&w);

    // старт
    if api().is_authorized() {
        ui.set_logged_in(true);
        load_list(&w, ListKind::Home, true);
    } else {
        ui.set_page("login".into());
    }
    if settings::current().check_updates_on_start {
        check_updates(&w, false);
    }
    // загрузки, прерванные закрытием приложения
    for e in downloads::list() {
        if matches!(e.status, downloads::DlStatus::Running | downloads::DlStatus::Queued) {
            downloads::remove(&e.id);
        }
    }

    ui.run()
}

fn check_updates(weak: &Weak<MainWindow>, verbose: bool) {
    let w = weak.clone();
    runtime().spawn(async move {
        match updates::check().await {
            Ok(info) => {
                let text = if info.is_newer {
                    format!(
                        "Доступна новая версия {}.\n{}\n{}",
                        info.display_name(),
                        info.download_url.clone().unwrap_or_else(|| info.page_url.clone()),
                        info.notes.chars().take(600).collect::<String>()
                    )
                } else if info.is_older {
                    format!("Установлена более новая сборка ({}), чем опубликованная ({}).", updates::release_name(), info.display_name())
                } else {
                    format!("Установлена актуальная версия {}.", updates::release_name())
                };
                if info.is_newer && !verbose {
                    toast(&w, format!("Доступна новая версия {}", info.display_name()));
                }
                let _ = w.upgrade_in_event_loop(move |ui| ui.set_update_text(text.into()));
            }
            Err(e) => {
                if verbose {
                    toast(&w, format!("Не удалось проверить обновления: {e}"));
                }
            }
        }
    });
}

fn run_sync(weak: &Weak<MainWindow>, import_nick: Option<String>) {
    if sync::is_running() {
        toast(weak, "Синхронизация уже выполняется");
        return;
    }
    let w = weak.clone();
    let _ = weak.upgrade_in_event_loop(|ui| {
        ui.set_sync_running(true);
        ui.set_sync_text("Запуск…".into());
        ui.set_sync_progress(0.0);
    });
    runtime().spawn(async move {
        let wp = w.clone();
        let progress: sync::ProgressFn = Arc::new(move |text: String, fraction: f64| {
            let _ = wp.upgrade_in_event_loop(move |ui| {
                ui.set_sync_text(text.into());
                ui.set_sync_progress(fraction as f32);
            });
        });
        let report = match import_nick {
            Some(nick) => sync::import(&nick, progress).await,
            None => sync::export(progress).await,
        };
        let summary = report.summary();
        let _ = w.upgrade_in_event_loop(move |ui| {
            ui.set_sync_running(false);
            ui.set_sync_text(summary.into());
            refresh_settings_info(&ui);
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_colors() {
        assert_eq!(parse_hex_color("#FF8A00"), Some((255, 138, 0)));
        assert_eq!(parse_hex_color("00ff00"), Some((0, 255, 0)));
        assert_eq!(parse_hex_color("#abc"), None);
        assert_eq!(parse_hex_color("zzzzzz"), None);
    }

    #[test]
    fn weekday_in_range() {
        assert!(weekday_index() < 7);
    }
}

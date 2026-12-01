//! Загрузка серий: прямые MP4 и HLS (плейлист + сегменты + ключи AES-128 сохраняются локально
//! вместе с переписанным `index.m3u8`). Загрузки сгруппированы по названию аниме; состояние
//! хранится в `Store`; можно ставить на паузу/отменять; сегменты докачиваются с повторами.

use crate::storage::store;
use crate::streams::{Headers, Stream, StreamKind};
use crate::util::{absolutize, data_dir, now_secs, AniError, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tokio::io::AsyncWriteExt;

const NS: &str = "downloads_v1";

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub enum DlStatus {
    Queued,
    Running,
    Done,
    Failed,
    Cancelled,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct DownloadEntry {
    pub id: String,
    pub release_id: i64,
    pub release_title: String,
    pub episode_title: String,
    pub position: i64,
    pub source_id: i64,
    pub status: DlStatus,
    pub progress: f64,
    /// Файл для воспроизведения (mp4 или index.m3u8).
    pub path: String,
    pub bytes: u64,
    pub error: String,
    pub created: u64,
}

pub fn entry_id(release_id: i64, source_id: i64, position: i64) -> String {
    format!("{release_id}-{source_id}-{position}")
}

pub fn list() -> Vec<DownloadEntry> {
    let mut v: Vec<DownloadEntry> = store().entries(NS).into_iter().filter_map(|(_, v)| serde_json::from_value(v).ok()).collect();
    v.sort_by(|a, b| a.release_title.cmp(&b.release_title).then(a.position.cmp(&b.position)));
    v
}

pub fn get(id: &str) -> Option<DownloadEntry> {
    store().get(NS, id)
}

fn put(e: &DownloadEntry) {
    store().set(NS, &e.id, e);
}

/// Группировка по названию аниме (вкладка «Загрузки»).
pub fn grouped() -> Vec<(String, Vec<DownloadEntry>)> {
    let mut map: Vec<(String, Vec<DownloadEntry>)> = Vec::new();
    for e in list() {
        match map.iter_mut().find(|(t, _)| *t == e.release_title) {
            Some((_, v)) => v.push(e),
            None => map.push((e.release_title.clone(), vec![e])),
        }
    }
    map
}

fn cancel_flags() -> &'static parking_lot::Mutex<HashMap<String, Arc<AtomicBool>>> {
    static F: OnceLock<parking_lot::Mutex<HashMap<String, Arc<AtomicBool>>>> = OnceLock::new();
    F.get_or_init(|| parking_lot::Mutex::new(HashMap::new()))
}

fn slot() -> &'static tokio::sync::Semaphore {
    static S: OnceLock<tokio::sync::Semaphore> = OnceLock::new();
    S.get_or_init(|| tokio::sync::Semaphore::new(1))
}

pub fn cancel(id: &str) {
    if let Some(f) = cancel_flags().lock().get(id) {
        f.store(true, Ordering::SeqCst);
    }
}

pub fn remove(id: &str) {
    cancel(id);
    if let Some(e) = get(id) {
        let p = PathBuf::from(&e.path);
        if p.file_name().map(|n| n == "index.m3u8").unwrap_or(false) {
            if let Some(dir) = p.parent() {
                let _ = std::fs::remove_dir_all(dir);
            }
        } else {
            let _ = std::fs::remove_file(p);
        }
    }
    store().remove(NS, id);
}

/// Отдельный клиент для загрузок. У общего клиента `http()` стоит общий таймаут запроса 20 с,
/// из-за чего любая большая серия обрывалась на середине. Здесь ограничены только установка
/// соединения и пауза между порциями данных (см. `STALL_TIMEOUT`), а сжатие отключено, чтобы
/// `Range`/`Content-Length` соответствовали реальным байтам файла.
fn dl_http() -> &'static reqwest::Client {
    static C: OnceLock<reqwest::Client> = OnceLock::new();
    C.get_or_init(|| {
        reqwest::Client::builder()
            .user_agent(crate::util::BROWSER_UA)
            .connect_timeout(Duration::from_secs(12))
            .pool_idle_timeout(Duration::from_secs(20))
            .no_gzip()
            .no_brotli()
            .build()
            .expect("download http client")
    })
}

/// Если за это время не пришло ни байта — считаем соединение зависшим и пробуем докачать.
const STALL_TIMEOUT: Duration = Duration::from_secs(25);
const MAX_ATTEMPTS: u64 = 6;

fn headers_req(url: &str, h: &Headers) -> reqwest::RequestBuilder {
    let mut r = dl_http().get(url);
    for (k, v) in h {
        r = r.header(k.as_str(), v.as_str());
    }
    r
}

async fn fetch_text(url: &str, h: &Headers) -> Result<String> {
    let mut last = AniError::Cancelled;
    for attempt in 0..3u64 {
        let res: Result<String> = async {
            let resp = tokio::time::timeout(Duration::from_secs(30), headers_req(url, h).send())
                .await
                .map_err(|_| AniError::Network("таймаут ответа".into()))??;
            if !resp.status().is_success() {
                return Err(AniError::Http(resp.status().as_u16()));
            }
            let bytes = tokio::time::timeout(Duration::from_secs(30), resp.bytes())
                .await
                .map_err(|_| AniError::Network("таймаут чтения".into()))??;
            Ok(crate::util::decode_body(&bytes))
        }
        .await;
        match res {
            Ok(t) => return Ok(t),
            // Клиентские ошибки (403/404) повторять бессмысленно.
            Err(AniError::Http(c)) if (400..500).contains(&c) && c != 408 && c != 429 => return Err(AniError::Http(c)),
            Err(e) => {
                last = e;
                tokio::time::sleep(Duration::from_millis(600 * (attempt + 1))).await;
            }
        }
    }
    Err(last)
}

/// Разбирает `Content-Range: bytes 100-999/1000`.
fn parse_content_range(v: &str) -> Option<(u64, u64, Option<u64>)> {
    let value = v.trim().strip_prefix("bytes ")?;
    let (range, total) = value.split_once('/')?;
    let (start, end) = range.split_once('-')?;
    let start = start.parse::<u64>().ok()?;
    let end = end.parse::<u64>().ok()?;
    if end < start {
        return None;
    }
    let total = if total.trim() == "*" { None } else { Some(total.trim().parse::<u64>().ok()?) };
    if total.map(|n| end >= n).unwrap_or(false) {
        return None;
    }
    Some((start, end, total))
}

/// Общий размер из частичного Content-Range.
fn total_from_content_range(v: &str) -> Option<u64> {
    parse_content_range(v).and_then(|(_, _, total)| total)
}

/// Полный размер из ответа 416: `Content-Range: bytes */1000`.
fn total_from_unsatisfied_range(v: &str) -> Option<u64> {
    v.trim().strip_prefix("bytes */")?.parse::<u64>().ok()
}

/// Скачивает файл во временный `*.part` с докачкой (`Range`) и атомарным переименованием.
/// `on_bytes(скачано_всего, размер_файла)` вызывается по мере поступления данных.
async fn download_file(
    url: &str,
    h: &Headers,
    dest: &Path,
    cancel: &AtomicBool,
    mut on_bytes: impl FnMut(u64, Option<u64>) + Send,
) -> Result<u64> {
    // Уже скачанный ранее файл (докачка HLS после сбоя) повторно не качаем.
    if let Ok(m) = tokio::fs::metadata(dest).await {
        if m.len() > 0 {
            on_bytes(m.len(), Some(m.len()));
            return Ok(m.len());
        }
    }
    let tmp = dest.with_extension("part");
    let mut last = AniError::Cancelled;
    for attempt in 0..MAX_ATTEMPTS {
        if cancel.load(Ordering::SeqCst) {
            return Err(AniError::Cancelled);
        }
        let result: Result<u64> = async {
            let have = tokio::fs::metadata(&tmp).await.map(|m| m.len()).unwrap_or(0);
            let mut req = headers_req(url, h);
            if have > 0 {
                req = req.header("Range", format!("bytes={have}-"));
            }
            let mut resp = tokio::time::timeout(STALL_TIMEOUT, req.send())
                .await
                .map_err(|_| AniError::Network("таймаут ответа сервера".into()))??;
            let status = resp.status().as_u16();
            if status == 416 && have > 0 {
                let reported_total = resp
                    .headers()
                    .get("content-range")
                    .and_then(|v| v.to_str().ok())
                    .and_then(total_from_unsatisfied_range);
                if reported_total == Some(have) {
                    // 416 подтверждает завершение только если сервер сообщает ровно наш размер.
                    tokio::fs::rename(&tmp, dest).await?;
                    return Ok(have);
                }
                // Локальная часть не соответствует текущему ресурсу — сбрасываем её и повторяем с нуля.
                let _ = tokio::fs::remove_file(&tmp).await;
                return Err(AniError::Network("сервер отклонил Range: размер частичного файла не совпадает".into()));
            }
            if !(status == 200 || status == 206) {
                return Err(AniError::Http(status));
            }

            let (mut file, mut total, total_len, expected_segment) = if status == 206 {
                let raw_range = resp
                    .headers()
                    .get("content-range")
                    .and_then(|v| v.to_str().ok())
                    .ok_or_else(|| AniError::Network("ответ 206 без Content-Range".into()))?;
                let (start, end, full_len) = parse_content_range(raw_range)
                    .ok_or_else(|| AniError::Network("некорректный Content-Range".into()))?;
                if start != have {
                    let _ = tokio::fs::remove_file(&tmp).await;
                    return Err(AniError::Network(format!("Range начался с {start}, ожидался {have}")));
                }
                let segment_len = end - start + 1;
                if resp.content_length().map(|n| n != segment_len).unwrap_or(false) {
                    return Err(AniError::Network("Content-Length не совпадает с Content-Range".into()));
                }
                let file = if have > 0 {
                    tokio::fs::OpenOptions::new().append(true).open(&tmp).await?
                } else {
                    tokio::fs::File::create(&tmp).await?
                };
                (file, have, full_len, Some(segment_len))
            } else {
                // Сервер не поддерживает Range (или это первая попытка) — качаем с начала.
                let len = resp.content_length();
                (tokio::fs::File::create(&tmp).await?, 0u64, len, len)
            };
            let mut received = 0u64;
            on_bytes(total, total_len);
            loop {
                let chunk = tokio::time::timeout(STALL_TIMEOUT, resp.chunk())
                    .await
                    .map_err(|_| AniError::Network("поток данных завис".into()))??;
                let Some(chunk) = chunk else { break };
                if cancel.load(Ordering::SeqCst) {
                    return Err(AniError::Cancelled);
                }
                file.write_all(&chunk).await?;
                let chunk_len = chunk.len() as u64;
                total += chunk_len;
                received += chunk_len;
                on_bytes(total, total_len);
            }
            file.flush().await?;
            drop(file);
            if let Some(expected) = expected_segment {
                if received != expected {
                    return Err(AniError::Network(format!("получено {received} из {expected} байт диапазона")));
                }
            }
            if let Some(expected) = total_len {
                if total != expected {
                    return Err(AniError::Network(format!("получено {total} из {expected} байт файла")));
                }
            }
            if total == 0 {
                return Err(AniError::Network("пустой ответ".into()));
            }
            tokio::fs::rename(&tmp, dest).await?;
            Ok(total)
        }
        .await;

        match result {
            Ok(n) => return Ok(n),
            Err(AniError::Cancelled) => return Err(AniError::Cancelled),
            Err(AniError::Http(c)) if (400..500).contains(&c) && c != 408 && c != 429 => return Err(AniError::Http(c)),
            Err(e) => {
                last = e;
                tokio::time::sleep(Duration::from_millis(700 * (attempt + 1))).await;
            }
        }
    }
    Err(last)
}

/// Расширение сегмента по его URL (нужно mpv/ffmpeg: HLS-демуксер проверяет список расширений).
fn segment_ext(url: &str) -> &'static str {
    let path = url.split(['?', '#']).next().unwrap_or("");
    let ext = path.rsplit('/').next().and_then(|f| f.rsplit_once('.')).map(|(_, e)| e.to_ascii_lowercase()).unwrap_or_default();
    match ext.as_str() {
        "m4s" => "m4s",
        "mp4" => "mp4",
        "m4v" => "m4v",
        "m4a" => "m4a",
        "aac" => "aac",
        "mp3" => "mp3",
        "cmfv" => "m4s",
        "cmfa" => "m4s",
        _ => "ts",
    }
}

/// Разбор media-плейлиста: возвращает переписанный плейлист и список (url, локальное имя).
/// Ключи (`.key`) и init-сегменты (`.mp4`) получают понятные расширения, а в конец плейлиста
/// добавляется `#EXT-X-ENDLIST`, чтобы плеер считал загруженную серию обычным видео
/// с длительностью и перемоткой.
pub fn localize_playlist(text: &str, base: &str) -> (String, Vec<(String, String)>) {
    let mut out = String::new();
    let mut files: Vec<(String, String)> = Vec::new();
    let mut n = 0usize;
    let mut has_end = false;
    for line in text.lines() {
        let t = line.trim();
        if t.is_empty() {
            continue;
        }
        if t.starts_with("#EXT-X-KEY") || t.starts_with("#EXT-X-MAP") {
            if let Some(start) = t.find("URI=\"") {
                let rest = &t[start + 5..];
                if let Some(end) = rest.find('"') {
                    let uri = &rest[..end];
                    let ext = if t.starts_with("#EXT-X-KEY") { "key" } else { "mp4" };
                    let name = format!("aux{n}.{ext}");
                    n += 1;
                    files.push((absolutize(uri, base), name.clone()));
                    out.push_str(&format!("{}URI=\"{name}\"{}\n", &t[..start], &rest[end + 1..]));
                    continue;
                }
            }
            out.push_str(t);
            out.push('\n');
        } else if t.starts_with('#') {
            if t.starts_with("#EXT-X-ENDLIST") {
                has_end = true;
            }
            out.push_str(t);
            out.push('\n');
        } else {
            let abs = absolutize(t, base);
            let name = format!("seg{n:05}.{}", segment_ext(&abs));
            n += 1;
            files.push((abs, name.clone()));
            out.push_str(&name);
            out.push('\n');
        }
    }
    if !has_end && !files.is_empty() {
        out.push_str("#EXT-X-ENDLIST\n");
    }
    (out, files)
}

/// Выбор варианта мастер-плейлиста с наибольшим BANDWIDTH.
pub fn best_variant(master: &str, base: &str) -> Option<String> {
    let mut best: Option<(u64, String)> = None;
    let mut lines = master.lines();
    while let Some(l) = lines.next() {
        if let Some(attrs) = l.strip_prefix("#EXT-X-STREAM-INF:") {
            let bw = attrs
                .split(',')
                .find_map(|a| a.trim().strip_prefix("BANDWIDTH="))
                .and_then(|b| b.parse::<u64>().ok())
                .unwrap_or(0);
            if let Some(uri) = lines.next() {
                let uri = uri.trim();
                if !uri.is_empty() && !uri.starts_with('#') && best.as_ref().map(|b| bw >= b.0).unwrap_or(true) {
                    best = Some((bw, absolutize(uri, base)));
                }
            }
        }
    }
    best.map(|b| b.1)
}

pub struct Request {
    pub release_id: i64,
    pub release_title: String,
    pub episode_title: String,
    pub position: i64,
    pub source_id: i64,
    pub stream: Stream,
}

/// Ставит загрузку в очередь и выполняет (по одной за раз). Возвращает id.
pub fn start(req: Request, on_update: Arc<dyn Fn(DownloadEntry) + Send + Sync>) -> String {
    let id = entry_id(req.release_id, req.source_id, req.position);
    if let Some(existing) = get(&id) {
        if matches!(&existing.status, DlStatus::Queued | DlStatus::Running | DlStatus::Done) {
            on_update(existing);
            return id;
        }
    }

    let flag = Arc::new(AtomicBool::new(false));
    {
        let mut active = cancel_flags().lock();
        if active.contains_key(&id) {
            return id;
        }
        active.insert(id.clone(), flag.clone());
    }

    let dir = data_dir().join("downloads").join(&id);
    let _ = std::fs::create_dir_all(&dir);
    let is_hls = req.stream.kind == StreamKind::Hls;
    let path = if is_hls { dir.join("index.m3u8") } else { dir.join("video.mp4") };
    let entry = DownloadEntry {
        id: id.clone(),
        release_id: req.release_id,
        release_title: req.release_title,
        episode_title: req.episode_title,
        position: req.position,
        source_id: req.source_id,
        status: DlStatus::Queued,
        progress: 0.0,
        path: path.to_string_lossy().into_owned(),
        bytes: 0,
        error: String::new(),
        created: now_secs(),
    };
    put(&entry);
    on_update(entry.clone());
    let id2 = id.clone();
    crate::util::runtime().spawn(async move {
        let _permit = slot().acquire().await.ok();
        let mut e = entry;
        e.status = DlStatus::Running;
        put(&e);
        on_update(e.clone());
        let result = if flag.load(Ordering::SeqCst) {
            // Отменили, пока загрузка стояла в очереди.
            Err(AniError::Cancelled)
        } else {
            run(&req.stream, &dir, &path, &flag, &mut |progress, bytes| {
                e.progress = progress;
                e.bytes = bytes;
                on_update(e.clone());
            })
            .await
        };
        let result = if flag.load(Ordering::SeqCst) { Err(AniError::Cancelled) } else { result };
        match result {
            Ok(bytes) => {
                e.status = DlStatus::Done;
                e.progress = 1.0;
                e.bytes = bytes;
            }
            Err(AniError::Cancelled) => e.status = DlStatus::Cancelled,
            Err(err) => {
                e.status = DlStatus::Failed;
                e.error = err.to_string();
            }
        }
        // При ошибке файлы остаются на диске: повторный запуск докачает уже полученные части.
        if e.status == DlStatus::Cancelled {
            let _ = std::fs::remove_dir_all(&dir);
        }
        if e.status == DlStatus::Cancelled {
            // Отменённая/удалённая загрузка не должна «воскресать» в списке.
            store().remove(NS, &id2);
        } else {
            put(&e);
        }
        on_update(e);
        cancel_flags().lock().remove(&id2);
    });
    id
}

async fn run(stream: &Stream, dir: &Path, path: &Path, cancel: &Arc<AtomicBool>, on_progress: &mut (dyn FnMut(f64, u64) + Send)) -> Result<u64> {
    std::fs::create_dir_all(dir)?;
    match stream.kind {
        StreamKind::Hls => {
            let mut url = stream.url.clone();
            let mut text = fetch_text(&url, &stream.headers).await?;
            if text.contains("#EXT-X-STREAM-INF") {
                url = best_variant(&text, &url).ok_or_else(|| AniError::Parse("в мастер-плейлисте нет вариантов".into()))?;
                text = fetch_text(&url, &stream.headers).await?;
            }
            if !text.contains("#EXTM3U") {
                return Err(AniError::Parse("ответ не похож на HLS-плейлист".into()));
            }
            if text.contains("#EXT-X-BYTERANGE") {
                return Err(AniError::Unsupported("HLS с byte-range не поддерживается".into()));
            }
            let (local, files) = localize_playlist(&text, &url);
            if files.is_empty() {
                return Err(AniError::Parse("плейлист пуст".into()));
            }
            let total = files.len();
            // Несколько сегментов параллельно; уже скачанные (после сбоя) пропускаются.
            let sem = Arc::new(tokio::sync::Semaphore::new(4));
            let mut set = tokio::task::JoinSet::new();
            for (u, name) in files {
                let (sem, headers, dest, cancel) = (sem.clone(), stream.headers.clone(), dir.join(&name), cancel.clone());
                set.spawn(async move {
                    let _permit = sem.acquire_owned().await.ok();
                    download_file(&u, &headers, &dest, &cancel, |_, _| {}).await
                });
            }

            let (mut done, mut bytes) = (0usize, 0u64);
            while let Some(res) = set.join_next().await {
                match res {
                    Ok(Ok(n)) => {
                        done += 1;
                        bytes += n;
                        // 99% максимум до записи плейлиста — «готово» ставится только после него.
                        on_progress((done as f64 / total as f64).min(0.99), bytes);
                    }
                    Ok(Err(e)) => {
                        set.abort_all();
                        return Err(e);
                    }
                    Err(e) => {
                        set.abort_all();
                        return Err(AniError::Parse(format!("задача загрузки: {e}")));
                    }
                }
            }
            // Плейлист пишем в последнюю очередь и атомарно: он служит признаком полной загрузки.
            let tmp = path.with_extension("m3u8.part");
            tokio::fs::write(&tmp, local).await?;
            tokio::fs::rename(&tmp, path).await?;
            on_progress(1.0, bytes);
            Ok(bytes)
        }
        StreamKind::Mp4 | StreamKind::Unknown | StreamKind::Dash => {
            if stream.kind == StreamKind::Dash {
                return Err(AniError::Unsupported("загрузка DASH не поддерживается".into()));
            }
            let mut last_emit = std::time::Instant::now() - Duration::from_secs(1);
            let n = download_file(&stream.url, &stream.headers, path, cancel, |done, len| {
                let finished = len.map(|t| done >= t).unwrap_or(false);
                if finished || last_emit.elapsed() >= Duration::from_millis(250) {
                    last_emit = std::time::Instant::now();
                    let frac = len.filter(|t| *t > 0).map(|t| (done as f64 / t as f64).min(0.99)).unwrap_or(0.0);
                    on_progress(frac, done);
                }
            })
            .await?;
            on_progress(1.0, n);
            Ok(n)
        }
    }
}

/// Загрузки, прерванные закрытием приложения, остаются в базе со статусом «в очереди/идёт».
/// Без этого такие записи висели навсегда, а повторное нажатие «скачать» отвечало «уже загружается».
/// Вызывать один раз при старте: записи помечаются ошибкой, частично скачанные файлы сохраняются для докачки.
pub fn recover_interrupted() -> usize {
    let active = cancel_flags().lock();
    let mut fixed = 0;
    for mut e in list() {
        if matches!(e.status, DlStatus::Queued | DlStatus::Running) && !active.contains_key(&e.id) {
            e.status = DlStatus::Failed;
            e.error = "прервано — нажмите «скачать» ещё раз, чтобы докачать".into();
            put(&e);
            fixed += 1;
        }
    }
    fixed
}

/// Размер всех загрузок на диске.
pub fn total_bytes() -> u64 {
    list().iter().filter(|e| e.status == DlStatus::Done).map(|e| e.bytes).sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn playlist_localization() {
        let pl = "#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"key.bin\"\n#EXTINF:4.0,\nhttps://cdn/a/1.ts\n#EXTINF:4.0,\n2.ts\n#EXT-X-ENDLIST\n";
        let (out, files) = localize_playlist(pl, "https://cdn/a/index.m3u8");
        assert_eq!(files.len(), 3);
        assert_eq!(files[0].0, "https://cdn/a/key.bin");
        assert!(out.contains("URI=\"aux0.key\""));
        assert!(out.contains("seg00001.ts"));
        assert!(out.contains("#EXT-X-ENDLIST"));
        assert_eq!(files[2].0, "https://cdn/a/2.ts");
    }

    #[test]
    fn playlist_gets_endlist_and_extensions() {
        let pl = "#EXTM3U\n#EXT-X-MAP:URI=\"init.mp4?x=1\"\n#EXTINF:4.0,\nhttps://cdn/a/1.m4s?token=abc\n#EXTINF:4.0,\nhttps://cdn/a/2\n";
        let (out, files) = localize_playlist(pl, "https://cdn/a/index.m3u8");
        assert_eq!(files.len(), 3);
        assert_eq!(files[0].1, "aux0.mp4");
        assert_eq!(files[1].1, "seg00001.m4s");
        assert_eq!(files[2].1, "seg00002.ts");
        assert!(out.trim_end().ends_with("#EXT-X-ENDLIST"));
    }

    #[test]
    fn content_range_total() {
        assert_eq!(parse_content_range("bytes 100-999/1000"), Some((100, 999, Some(1000))));
        assert_eq!(parse_content_range("bytes 0-99/*"), Some((0, 99, None)));
        assert_eq!(total_from_content_range("bytes 100-999/1000"), Some(1000));
        assert_eq!(parse_content_range("bytes 10-9/100"), None);
        assert_eq!(parse_content_range("bytes 100-1000/1000"), None);
        assert_eq!(parse_content_range("not a range"), None);
        assert_eq!(total_from_unsatisfied_range("bytes */1000"), Some(1000));
        assert_eq!(total_from_unsatisfied_range("bytes */*"), None);
    }

    #[test]
    fn picks_best_variant() {
        let m = "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=800000,RESOLUTION=640x360\nlow.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=2800000,RESOLUTION=1280x720\nhigh.m3u8\n";
        assert_eq!(best_variant(m, "https://c/x/master.m3u8").unwrap(), "https://c/x/high.m3u8");
    }

    // ───── интеграционные проверки на локальном HTTP-сервере ─────

    use std::sync::atomic::AtomicUsize;
    use tokio::io::AsyncReadExt;
    use tokio::net::TcpListener;

    /// Мини-сервер: `/v.mp4` обрывает первое соединение на полпути и умеет `Range`,
    /// `/index.m3u8` отдаёт плейлист из трёх сегментов, `/segN.ts` — данные сегмента.
    async fn mock_server(body: Arc<Vec<u8>>, hits: Arc<AtomicUsize>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else { break };
                let (body, hits) = (body.clone(), hits.clone());
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]).to_string();
                    let path = req.split_whitespace().nth(1).unwrap_or("/").to_string();
                    let range = req.lines().find_map(|l| l.to_ascii_lowercase().strip_prefix("range: bytes=").map(|r| r.trim_end_matches('-').trim().parse::<usize>().unwrap_or(0)));
                    let reply: Vec<u8>;
                    if path == "/v.mp4" {
                        let nth = hits.fetch_add(1, Ordering::SeqCst);
                        let start = range.unwrap_or(0);
                        let part = &body[start..];
                        let mut head = if range.is_some() {
                            format!("HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len() - 1, body.len(), part.len())
                        } else {
                            format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", part.len())
                        }
                        .into_bytes();
                        if nth == 0 {
                            head.extend_from_slice(&part[..part.len() / 3]); // обрыв
                        } else {
                            head.extend_from_slice(part);
                        }
                        reply = head;
                    } else if path == "/index.m3u8" {
                        let pl = "#EXTM3U\n#EXT-X-TARGETDURATION:4\n#EXTINF:4,\nseg0.ts\n#EXTINF:4,\nseg1.ts\n#EXTINF:4,\nseg2.ts\n#EXT-X-ENDLIST\n";
                        reply = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{pl}", pl.len()).into_bytes();
                    } else {
                        let mut head = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", 5000).into_bytes();
                        head.extend(std::iter::repeat(7u8).take(5000));
                        reply = head;
                    }
                    let _ = sock.write_all(&reply).await;
                    let _ = sock.shutdown().await;
                });
            }
        });
        format!("http://{addr}")
    }

    fn tmp_dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("anilot-test-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[tokio::test]
    async fn mp4_resumes_after_dropped_connection() {
        let body: Arc<Vec<u8>> = Arc::new((0..300_000u32).map(|i| (i % 251) as u8).collect());
        let hits = Arc::new(AtomicUsize::new(0));
        let base = mock_server(body.clone(), hits.clone()).await;
        let dir = tmp_dir("mp4");
        let dest = dir.join("video.mp4");
        let cancel = AtomicBool::new(false);
        let n = download_file(&format!("{base}/v.mp4"), &Headers::default(), &dest, &cancel, |_, _| {}).await.expect("download");
        assert_eq!(n as usize, body.len());
        assert_eq!(std::fs::read(&dest).unwrap(), *body, "файл после докачки должен совпасть байт в байт");
        assert!(hits.load(Ordering::SeqCst) >= 2, "должна быть повторная попытка с Range");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn hls_downloads_all_segments_and_writes_local_playlist() {
        let hits = Arc::new(AtomicUsize::new(0));
        let base = mock_server(Arc::new(vec![]), hits).await;
        let dir = tmp_dir("hls");
        let path = dir.join("index.m3u8");
        let stream = Stream { url: format!("{base}/index.m3u8"), quality: "720".into(), kind: StreamKind::Hls, headers: Headers::default() };
        let cancel = Arc::new(AtomicBool::new(false));
        let mut last = 0.0;
        let bytes = run(&stream, &dir, &path, &cancel, &mut |p, _| last = p).await.expect("hls");
        assert_eq!(bytes, 15_000);
        assert_eq!(last, 1.0);
        let pl = std::fs::read_to_string(&path).unwrap();
        assert!(pl.contains("seg00000.ts") && pl.contains("seg00002.ts") && pl.contains("#EXT-X-ENDLIST"));
        for i in 0..3 {
            assert!(dir.join(format!("seg{i:05}.ts")).exists());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}

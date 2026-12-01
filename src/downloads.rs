//! Загрузка серий: прямые MP4 и HLS (плейлист + сегменты + ключи AES-128 сохраняются локально
//! вместе с переписанным `index.m3u8`). Загрузки сгруппированы по названию аниме; состояние
//! хранится в `Store`; можно ставить на паузу/отменять; сегменты докачиваются с повторами.

use crate::storage::store;
use crate::streams::{Headers, Stream, StreamKind};
use crate::util::{absolutize, data_dir, http, now_secs, AniError, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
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

fn headers_req(url: &str, h: &Headers) -> reqwest::RequestBuilder {
    let mut r = http().get(url).timeout(std::time::Duration::from_secs(60));
    for (k, v) in h {
        r = r.header(k.as_str(), v.as_str());
    }
    r
}

async fn fetch_text(url: &str, h: &Headers) -> Result<String> {
    let resp = headers_req(url, h).send().await?;
    if !resp.status().is_success() {
        return Err(AniError::Http(resp.status().as_u16()));
    }
    Ok(resp.text().await?)
}

async fn download_file(
    url: &str,
    h: &Headers,
    dest: &Path,
    cancel: &AtomicBool,
    mut on_bytes: impl FnMut(u64, Option<u64>) + Send,
) -> Result<u64> {
    let mut last = AniError::Cancelled;
    for attempt in 0..3u64 {
        if cancel.load(Ordering::SeqCst) {
            return Err(AniError::Cancelled);
        }

        let result: Result<u64> = async {
            let mut resp = headers_req(url, h).send().await?;
            if !resp.status().is_success() {
                return Err(AniError::Http(resp.status().as_u16()));
            }

            let total_len = resp.content_length();
            let tmp = dest.with_extension("part");
            let mut file = tokio::fs::File::create(&tmp).await?;
            let mut total = 0u64;
            // Сбрасываем счётчик при повторной попытке, чтобы прогресс не превысил 100%.
            on_bytes(0, total_len);

            while let Some(chunk) = resp.chunk().await? {
                if cancel.load(Ordering::SeqCst) {
                    return Err(AniError::Cancelled);
                }
                file.write_all(&chunk).await?;
                total += chunk.len() as u64;
                on_bytes(chunk.len() as u64, total_len);
            }

            file.flush().await?;
            drop(file);
            tokio::fs::rename(&tmp, dest).await?;
            Ok(total)
        }
        .await;

        match result {
            Ok(n) => return Ok(n),
            Err(AniError::Cancelled) => return Err(AniError::Cancelled),
            Err(e) => {
                last = e;
                tokio::time::sleep(std::time::Duration::from_millis(700 * (attempt + 1))).await;
            }
        }
    }
    Err(last)
}

/// Разбор media-плейлиста: возвращает переписанный плейлист и список (url, локальное имя).
pub fn localize_playlist(text: &str, base: &str) -> (String, Vec<(String, String)>) {
    let mut out = String::new();
    let mut files: Vec<(String, String)> = Vec::new();
    let mut n = 0usize;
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
                    let name = format!("aux{n}.bin");
                    n += 1;
                    files.push((absolutize(uri, base), name.clone()));
                    out.push_str(&format!("{}URI=\"{name}\"{}\n", &t[..start], &rest[end + 1..]));
                    continue;
                }
            }
            out.push_str(t);
            out.push('\n');
        } else if t.starts_with('#') {
            out.push_str(t);
            out.push('\n');
        } else {
            let name = format!("seg{n:05}.ts");
            n += 1;
            files.push((absolutize(t, base), name.clone()));
            out.push_str(&name);
            out.push('\n');
        }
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
        let result = run(&req.stream, &dir, &path, &flag, &mut |progress, bytes| {
            e.progress = progress;
            e.bytes = bytes;
            on_update(e.clone());
        })
        .await;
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
        if e.status != DlStatus::Done {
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
    match stream.kind {
        StreamKind::Hls => {
            let mut url = stream.url.clone();
            let mut text = fetch_text(&url, &stream.headers).await?;
            if text.contains("#EXT-X-STREAM-INF") {
                url = best_variant(&text, &url).ok_or_else(|| AniError::Parse("в мастер-плейлисте нет вариантов".into()))?;
                text = fetch_text(&url, &stream.headers).await?;
            }
            let (local, files) = localize_playlist(&text, &url);
            if files.is_empty() {
                return Err(AniError::Parse("плейлист пуст".into()));
            }
            let total = files.len();
            // Одновременно качаем несколько сегментов вместо последовательной загрузки.
            let sem = Arc::new(tokio::sync::Semaphore::new(6));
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
                        on_progress(done as f64 / total as f64, bytes);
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
            tokio::fs::write(path, local).await?;
            Ok(bytes)
        }
        StreamKind::Mp4 | StreamKind::Unknown | StreamKind::Dash => {
            if stream.kind == StreamKind::Dash {
                return Err(AniError::Unsupported("загрузка DASH не поддерживается".into()));
            }
            let mut got = 0u64;
            let mut last_pct = -1i32;
            let n = download_file(&stream.url, &stream.headers, path, cancel, |b, len| {
                if b == 0 {
                    got = 0;
                    last_pct = -1;
                    on_progress(0.0, 0);
                    return;
                }
                got += b;
                if let Some(total) = len.filter(|t| *t > 0) {
                    let frac = (got as f64 / total as f64).min(1.0);
                    let pct = (frac * 100.0) as i32;
                    if pct != last_pct {
                        last_pct = pct;
                        on_progress(frac, got);
                    }
                }
            })
            .await?;
            on_progress(1.0, n);
            Ok(n)
        }
    }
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
        assert!(out.contains("URI=\"aux0.bin\""));
        assert!(out.contains("seg00001.ts"));
        assert!(out.contains("#EXT-X-ENDLIST"));
        assert_eq!(files[2].0, "https://cdn/a/2.ts");
    }

    #[test]
    fn picks_best_variant() {
        let m = "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=800000,RESOLUTION=640x360\nlow.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=2800000,RESOLUTION=1280x720\nhigh.m3u8\n";
        assert_eq!(best_variant(m, "https://c/x/master.m3u8").unwrap(), "https://c/x/high.m3u8");
    }
}

//! Многоступенчатая загрузка изображений.
//!
//! 1. HTTPS Upgrade — `//host` и `http://` превращаются в `https://`.
//! 2. Direct — прямая загрузка с исходного CDN.
//! 3. Proxy — шаблон прокси из настроек (`{url}`).
//! 4. Alternative — зеркала `anixmirai.com` / `anixsekai.com` для доменов Anixart.
//! 5. Резервные обработчики — `images.weserv.nl` и `wsrv.nl` (с перекодированием в JPEG).
//!
//! Успешная стратегия запоминается для каждого хоста. Есть кэш в памяти и на диске,
//! ограничение параллельных загрузок и режимы Auto / Direct / Proxy / Alternative.

use crate::settings::{self, ImageMode};
use crate::storage::store;
use crate::util::{data_dir, host_of, http, https_upgrade, AniError, Result};
use parking_lot::Mutex;
use sha2::{Digest, Sha256};
use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tokio::sync::Semaphore;

pub const MIRROR_DOMAINS: [&str; 2] = ["anixmirai.com", "anixsekai.com"];
/// Домены, для которых имеет смысл подмена на зеркало.
const ANIXART_DOMAINS: [&str; 4] = ["anixart.tv", "anixsekai.com", "anixmirai.com", "anixart.app"];

const MAX_PARALLEL: usize = 6;
const MEM_CACHE_BYTES: usize = 48 * 1024 * 1024;
const STRATEGY_NS: &str = "image_strategy";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Strategy {
    Direct,
    Proxy,
    Alternative,
    Weserv,
    WsrvRecode,
}

impl Strategy {
    pub const AUTO_ORDER: [Strategy; 5] =
        [Strategy::Direct, Strategy::Proxy, Strategy::Alternative, Strategy::Weserv, Strategy::WsrvRecode];

    pub fn name(self) -> &'static str {
        match self {
            Strategy::Direct => "direct",
            Strategy::Proxy => "proxy",
            Strategy::Alternative => "alternative",
            Strategy::Weserv => "weserv",
            Strategy::WsrvRecode => "wsrv",
        }
    }
    pub fn from_name(s: &str) -> Option<Strategy> {
        Self::AUTO_ORDER.into_iter().find(|x| x.name() == s)
    }
    fn timeout(self) -> Duration {
        match self {
            Strategy::Direct => Duration::from_secs(8),
            _ => Duration::from_secs(12),
        }
    }
}

fn encode_component(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes()).collect()
}

/// Заменяет регистрируемый домен на зеркало, сохраняя поддомен и путь.
pub fn mirror_urls(url: &str) -> Vec<String> {
    let Ok(parsed) = url::Url::parse(url) else { return vec![] };
    let Some(host) = parsed.host_str() else { return vec![] };
    let Some(base) = ANIXART_DOMAINS.iter().find(|d| host == **d || host.ends_with(&format!(".{d}"))) else {
        return vec![];
    };
    let sub = host.strip_suffix(base).unwrap_or("");
    MIRROR_DOMAINS
        .iter()
        .filter(|m| **m != *base)
        .filter_map(|m| {
            let mut u = parsed.clone();
            u.set_host(Some(&format!("{sub}{m}"))).ok()?;
            Some(u.to_string())
        })
        .collect()
}

/// Адреса, которые нужно попробовать для данной стратегии.
pub fn candidates(strategy: Strategy, url: &str, proxy_template: &str) -> Vec<String> {
    match strategy {
        Strategy::Direct => vec![url.to_string()],
        Strategy::Proxy => {
            if proxy_template.contains("{url}") {
                vec![proxy_template.replace("{url}", &encode_component(url))]
            } else {
                vec![]
            }
        }
        Strategy::Alternative => mirror_urls(url),
        Strategy::Weserv => vec![format!("https://images.weserv.nl/?url={}", encode_component(url))],
        Strategy::WsrvRecode => vec![format!("https://wsrv.nl/?url={}&output=jpg&q=85", encode_component(url))],
    }
}

/// Порядок стратегий для режима и (в Auto) с учётом запомненной для хоста.
pub fn plan(mode: ImageMode, remembered: Option<Strategy>) -> Vec<Strategy> {
    match mode {
        ImageMode::Direct => vec![Strategy::Direct],
        ImageMode::Proxy => vec![Strategy::Proxy],
        ImageMode::Alternative => vec![Strategy::Alternative],
        ImageMode::Auto => {
            let mut v = Vec::new();
            if let Some(s) = remembered {
                v.push(s);
            }
            for s in Strategy::AUTO_ORDER {
                if !v.contains(&s) {
                    v.push(s);
                }
            }
            v
        }
    }
}

fn looks_like_image(b: &[u8]) -> bool {
    b.len() > 16
        && (b.starts_with(&[0xFF, 0xD8, 0xFF])
            || b.starts_with(&[0x89, b'P', b'N', b'G'])
            || b.starts_with(b"GIF8")
            || (b.starts_with(b"RIFF") && &b[8..12] == b"WEBP"))
}

#[derive(Default)]
struct MemCache {
    map: HashMap<String, Arc<Vec<u8>>>,
    order: VecDeque<String>,
    bytes: usize,
}

impl MemCache {
    fn get(&self, k: &str) -> Option<Arc<Vec<u8>>> {
        self.map.get(k).cloned()
    }
    fn put(&mut self, k: String, v: Arc<Vec<u8>>) {
        if self.map.contains_key(&k) {
            return;
        }
        self.bytes += v.len();
        self.order.push_back(k.clone());
        self.map.insert(k, v);
        while self.bytes > MEM_CACHE_BYTES {
            let Some(old) = self.order.pop_front() else { break };
            if let Some(v) = self.map.remove(&old) {
                self.bytes -= v.len();
            }
        }
    }
}

pub struct Decoded {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

pub struct ImageLoader {
    sem: Semaphore,
    mem: Mutex<MemCache>,
    writes: AtomicUsize,
}

pub fn loader() -> &'static ImageLoader {
    static L: OnceLock<ImageLoader> = OnceLock::new();
    L.get_or_init(|| ImageLoader { sem: Semaphore::new(MAX_PARALLEL), mem: Mutex::new(MemCache::default()), writes: AtomicUsize::new(0) })
}

fn cache_dir() -> PathBuf {
    let d = data_dir().join("image_cache");
    let _ = std::fs::create_dir_all(&d);
    d
}

fn cache_key(url: &str) -> String {
    let digest = Sha256::digest(url.as_bytes());
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

impl ImageLoader {
    pub async fn fetch_bytes(&self, raw: &str) -> Result<Arc<Vec<u8>>> {
        let url = https_upgrade(raw);
        if url.is_empty() {
            return Err(AniError::NotFound("пустой адрес изображения".into()));
        }
        let key = cache_key(&url);
        if let Some(hit) = self.mem.lock().get(&key) {
            return Ok(hit);
        }
        let disk_path = cache_dir().join(&key);
        if let Ok(bytes) = tokio::fs::read(&disk_path).await {
            if looks_like_image(&bytes) {
                let arc = Arc::new(bytes);
                self.mem.lock().put(key, arc.clone());
                return Ok(arc);
            }
        }

        let _permit = self.sem.acquire().await.map_err(|_| AniError::Cancelled)?;
        let s = settings::current();
        let host = host_of(&url).unwrap_or_default();
        let remembered: Option<Strategy> = store().get::<String>(STRATEGY_NS, &host).and_then(|n| Strategy::from_name(&n));
        let mut last_err = AniError::NotFound("нет доступных способов загрузки".into());

        for strategy in plan(s.image_mode, remembered) {
            for cand in candidates(strategy, &url, &s.image_proxy_template) {
                match try_fetch(&cand, strategy.timeout()).await {
                    Ok(bytes) => {
                        if remembered != Some(strategy) {
                            store().set(STRATEGY_NS, &host, &strategy.name().to_string());
                        }
                        let arc = Arc::new(bytes);
                        let _ = tokio::fs::write(&disk_path, arc.as_slice()).await;
                        self.mem.lock().put(key, arc.clone());
                        if self.writes.fetch_add(1, Ordering::Relaxed) % 25 == 24 {
                            let max = s.max_cache_mb * 1024 * 1024;
                            tokio::task::spawn_blocking(move || trim_disk(max));
                        }
                        return Ok(arc);
                    }
                    Err(e) => last_err = e,
                }
            }
            if remembered == Some(strategy) {
                store().remove(STRATEGY_NS, &host); // запомненная стратегия перестала работать
            }
        }
        Err(last_err)
    }

    /// Загружает и декодирует изображение в RGBA, уменьшая до `max_dim` по большей стороне.
    pub async fn fetch_rgba(&self, raw: &str, max_dim: u32) -> Result<Decoded> {
        let bytes = self.fetch_bytes(raw).await?;
        tokio::task::spawn_blocking(move || {
            let img = image::load_from_memory(&bytes).map_err(|e| AniError::Parse(e.to_string()))?;
            let img = if img.width().max(img.height()) > max_dim { img.thumbnail(max_dim, max_dim) } else { img };
            let rgba = img.to_rgba8();
            Ok(Decoded { width: rgba.width(), height: rgba.height(), rgba: rgba.into_raw() })
        })
        .await
        .map_err(|e| AniError::Io(e.to_string()))?
    }
}

async fn try_fetch(url: &str, timeout: Duration) -> Result<Vec<u8>> {
    let resp = http()
        .get(url)
        .timeout(timeout)
        .header("Accept", "image/avif,image/webp,image/*,*/*;q=0.8")
        .send()
        .await?;
    let status = resp.status();
    if !status.is_success() {
        return Err(AniError::Http(status.as_u16()));
    }
    let bytes = resp.bytes().await?.to_vec();
    if !looks_like_image(&bytes) {
        return Err(AniError::Parse("ответ не является изображением".into()));
    }
    Ok(bytes)
}

/// Удаляет самые старые файлы кэша, пока размер не уложится в лимит.
pub fn trim_disk(max_bytes: u64) {
    let Ok(rd) = std::fs::read_dir(cache_dir()) else { return };
    let mut files: Vec<(std::time::SystemTime, u64, PathBuf)> = rd
        .flatten()
        .filter_map(|e| {
            let m = e.metadata().ok()?;
            Some((m.modified().ok()?, m.len(), e.path()))
        })
        .collect();
    let mut total: u64 = files.iter().map(|f| f.1).sum();
    files.sort_by_key(|f| f.0);
    for (_, len, path) in files {
        if total <= max_bytes {
            break;
        }
        if std::fs::remove_file(path).is_ok() {
            total = total.saturating_sub(len);
        }
    }
}

pub fn disk_cache_size() -> u64 {
    std::fs::read_dir(cache_dir())
        .map(|rd| rd.flatten().filter_map(|e| e.metadata().ok()).map(|m| m.len()).sum())
        .unwrap_or(0)
}

pub fn clear_cache() {
    if let Ok(rd) = std::fs::read_dir(cache_dir()) {
        for e in rd.flatten() {
            let _ = std::fs::remove_file(e.path());
        }
    }
    loader().mem.lock().map.clear();
    loader().mem.lock().order.clear();
    loader().mem.lock().bytes = 0;
    store().clear_ns(STRATEGY_NS);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auto_plan_puts_remembered_first() {
        let p = plan(ImageMode::Auto, Some(Strategy::Alternative));
        assert_eq!(p[0], Strategy::Alternative);
        assert_eq!(p.len(), 5);
        assert_eq!(plan(ImageMode::Direct, Some(Strategy::Proxy)), vec![Strategy::Direct]);
    }

    #[test]
    fn mirrors_replace_domain() {
        let m = mirror_urls("https://static.anixart.tv/img/a.jpg");
        assert_eq!(m.len(), 2);
        assert!(m[0].starts_with("https://static.anixmirai.com/"));
        assert!(m[1].starts_with("https://static.anixsekai.com/"));
        assert!(mirror_urls("https://example.com/a.jpg").is_empty());
    }

    #[test]
    fn proxy_template() {
        let c = candidates(Strategy::Proxy, "https://a.b/c.jpg", "https://wsrv.nl/?url={url}");
        assert_eq!(c, vec!["https://wsrv.nl/?url=https%3A%2F%2Fa.b%2Fc.jpg".to_string()]);
        assert!(candidates(Strategy::Proxy, "https://a.b/c.jpg", "").is_empty());
    }

    #[test]
    fn image_magic() {
        assert!(looks_like_image(&[0xFF, 0xD8, 0xFF, 0xE0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]));
        assert!(!looks_like_image(b"<html>not an image at all</html>"));
    }
}

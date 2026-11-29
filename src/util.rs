//! Общие утилиты: ошибки, runtime, HTTP-клиент, пути, нормализация URL и названий.

use std::path::PathBuf;
use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

pub type Result<T> = std::result::Result<T, AniError>;

#[derive(Debug, Clone, thiserror::Error)]
pub enum AniError {
    #[error("сеть: {0}")]
    Network(String),
    #[error("HTTP {0}")]
    Http(u16),
    #[error("разбор ответа: {0}")]
    Parse(String),
    #[error("ошибка API (код {0})")]
    Api(i64),
    #[error("не найдено: {0}")]
    NotFound(String),
    #[error("отменено")]
    Cancelled,
    #[error("не поддерживается: {0}")]
    Unsupported(String),
    #[error("ввод/вывод: {0}")]
    Io(String),
}

impl From<reqwest::Error> for AniError {
    fn from(e: reqwest::Error) -> Self {
        AniError::Network(e.without_url().to_string())
    }
}
impl From<serde_json::Error> for AniError {
    fn from(e: serde_json::Error) -> Self {
        AniError::Parse(e.to_string())
    }
}
impl From<std::io::Error> for AniError {
    fn from(e: std::io::Error) -> Self {
        AniError::Io(e.to_string())
    }
}

pub const BROWSER_UA: &str = "Mozilla/5.0 (iPhone; CPU iPhone OS 17_0 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/17.0 Mobile/15E148 Safari/604.1";

pub fn runtime() -> &'static tokio::runtime::Runtime {
    static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RT.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .enable_all()
            .thread_name("anilot-rt")
            .build()
            .expect("tokio runtime")
    })
}

pub fn http() -> &'static reqwest::Client {
    static C: OnceLock<reqwest::Client> = OnceLock::new();
    C.get_or_init(|| {
        reqwest::Client::builder()
            .user_agent(format!("AniLot/{}", crate::updates::RELEASE_NUMBER))
            .timeout(std::time::Duration::from_secs(20))
            .connect_timeout(std::time::Duration::from_secs(8))
            .build()
            .expect("http client")
    })
}

/// Клиент без автоматических редиректов (нужен, чтобы увидеть Location, например у Sibnet).
pub fn http_no_redirect() -> &'static reqwest::Client {
    static C: OnceLock<reqwest::Client> = OnceLock::new();
    C.get_or_init(|| {
        reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(std::time::Duration::from_secs(15))
            .build()
            .expect("http client")
    })
}

/// Каталог данных приложения. На Android путь задаёт `ANILOT_DATA_DIR` (internal_data_path).
pub fn data_dir() -> PathBuf {
    let dir = std::env::var_os("ANILOT_DATA_DIR")
        .map(PathBuf::from)
        .or_else(|| dirs::data_dir().map(|d| d.join("AniLot")))
        .unwrap_or_else(|| PathBuf::from("anilot-data"));
    let _ = std::fs::create_dir_all(&dir);
    dir
}

pub fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// HTTPS Upgrade: `//host/x` → `https://host/x`, `http://host/x` → `https://host/x`.
/// Локальные адреса и IP-литералы не трогаем.
pub fn https_upgrade(url: &str) -> String {
    let u = url.trim();
    if u.is_empty() {
        return String::new();
    }
    let candidate = if let Some(rest) = u.strip_prefix("//") {
        format!("https://{rest}")
    } else if let Some(rest) = u.strip_prefix("http://") {
        let host = rest.split(['/', ':', '?']).next().unwrap_or("");
        let is_ip = !host.is_empty() && host.chars().all(|c| c.is_ascii_digit() || c == '.');
        if host == "localhost" || is_ip {
            return u.to_string();
        }
        format!("https://{rest}")
    } else if !u.contains("://") && u.contains('.') && !u.starts_with('/') {
        format!("https://{u}")
    } else {
        u.to_string()
    };
    candidate
}

pub fn host_of(url: &str) -> Option<String> {
    url::Url::parse(&https_upgrade(url)).ok().and_then(|u| u.host_str().map(|h| h.to_lowercase()))
}

/// Нормализация названия для сопоставления: нижний регистр, только буквы и цифры.
pub fn normalize_title(s: &str) -> String {
    s.to_lowercase().chars().filter(|c| c.is_alphanumeric()).collect()
}

pub fn first_match(pattern: &str, text: &str) -> Option<String> {
    let re = regex::RegexBuilder::new(pattern).case_insensitive(true).build().ok()?;
    re.captures(text).and_then(|c| c.get(1)).map(|m| m.as_str().to_string())
}

/// Абсолютизация ссылки, найденной в HTML/JSON.
pub fn absolutize(link: &str, base: &str) -> String {
    let l = link.trim().replace("\\/", "/");
    if l.starts_with("//") {
        return format!("https:{l}");
    }
    if l.starts_with("http://") || l.starts_with("https://") {
        return l;
    }
    url::Url::parse(base)
        .and_then(|b| b.join(&l))
        .map(|u| u.to_string())
        .unwrap_or(l)
}

/// Декодирование тела: UTF-8, иначе Windows-1251 (Sibnet и др.).
pub fn decode_body(bytes: &[u8]) -> String {
    match std::str::from_utf8(bytes) {
        Ok(s) => s.to_string(),
        Err(_) => encoding_rs::WINDOWS_1251.decode(bytes).0.into_owned(),
    }
}

pub async fn get_text(url: &str, headers: &[(&str, &str)]) -> Result<(u16, String)> {
    let mut req = http().get(url).timeout(std::time::Duration::from_secs(15));
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    let resp = req.send().await?;
    let status = resp.status().as_u16();
    let bytes = resp.bytes().await?;
    Ok((status, decode_body(&bytes)))
}

pub fn fmt_time(secs: f64) -> String {
    let s = secs.max(0.0) as u64;
    if s >= 3600 {
        format!("{}:{:02}:{:02}", s / 3600, (s / 60) % 60, s % 60)
    } else {
        format!("{}:{:02}", s / 60, s % 60)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upgrades_urls() {
        assert_eq!(https_upgrade("//cdn.x.com/a.jpg"), "https://cdn.x.com/a.jpg");
        assert_eq!(https_upgrade("http://cdn.x.com/a.jpg"), "https://cdn.x.com/a.jpg");
        assert_eq!(https_upgrade("http://127.0.0.1:8080/a"), "http://127.0.0.1:8080/a");
        assert_eq!(https_upgrade("https://a.b/c"), "https://a.b/c");
        assert_eq!(https_upgrade(""), "");
    }

    #[test]
    fn normalizes() {
        assert_eq!(normalize_title("Fullmetal Alchemist: Brotherhood!"), "fullmetalalchemistbrotherhood");
    }

    #[test]
    fn time_format() {
        assert_eq!(fmt_time(65.0), "1:05");
        assert_eq!(fmt_time(3725.0), "1:02:05");
    }

    #[test]
    fn absolutizes() {
        assert_eq!(absolutize("/v/a.mp4", "https://video.sibnet.ru/x"), "https://video.sibnet.ru/v/a.mp4");
        assert_eq!(absolutize("//cdn/a.mp4", "https://x"), "https://cdn/a.mp4");
    }
}

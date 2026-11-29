//! HTTP-клиент Shikimori: OAuth2, лимиты запросов (5 rps / 90 rpm → пауза 0.7 с), refresh токена.

use super::ShikiAnime;
use crate::anixart::{ji, js};
use crate::settings;
use crate::storage::store;
use crate::util::{http, now_secs, AniError, Result};
use serde_json::{json, Value};
use std::sync::OnceLock;
use std::time::{Duration, Instant};
use tokio::sync::Mutex;

pub const BASE: &str = "https://shikimori.io";
pub const PUBLIC_API: &str = "https://shikimori.one";
/// Вне-полосный вариант для мобильных платформ и ручного ввода кода.
pub const REDIRECT_OOB: &str = "urn:ietf:wg:oauth:2.0:oob";
const MIN_INTERVAL: Duration = Duration::from_millis(700);
const UA: &str = "AniLot";

async fn throttle() {
    static LAST: OnceLock<Mutex<Option<Instant>>> = OnceLock::new();
    let m = LAST.get_or_init(|| Mutex::new(None));
    let mut last = m.lock().await;
    if let Some(t) = *last {
        let elapsed = t.elapsed();
        if elapsed < MIN_INTERVAL {
            tokio::time::sleep(MIN_INTERVAL - elapsed).await;
        }
    }
    *last = Some(Instant::now());
}

#[derive(Clone, Debug, Default)]
pub struct Account {
    pub user_id: i64,
    pub nickname: String,
}

pub fn account() -> Option<Account> {
    let user_id = store().get::<i64>("shikimori", "user_id")?;
    Some(Account { user_id, nickname: store().get::<String>("shikimori", "nickname").unwrap_or_default() })
}

pub fn is_authorized() -> bool {
    store().get::<String>("shikimori", "access_token").is_some()
}

pub fn sign_out() {
    store().clear_ns("shikimori");
}

pub fn authorize_url(redirect_uri: &str) -> String {
    let s = settings::current();
    let mut u = url::Url::parse(&format!("{BASE}/oauth/authorize")).unwrap();
    u.query_pairs_mut()
        .append_pair("client_id", &s.shikimori_client_id)
        .append_pair("redirect_uri", redirect_uri)
        .append_pair("response_type", "code")
        .append_pair("scope", "user_rates");
    u.to_string()
}

fn store_tokens(v: &Value) -> bool {
    let access = js(v, "access_token");
    if access.is_empty() {
        return false;
    }
    store().set("shikimori", "access_token", &access);
    let refresh = js(v, "refresh_token");
    if !refresh.is_empty() {
        store().set("shikimori", "refresh_token", &refresh);
    }
    let expires_in = ji(v, "expires_in").max(60) as u64;
    store().set("shikimori", "expires_at", &(now_secs() + expires_in));
    true
}

async fn token_request(form: Vec<(&str, String)>) -> Result<Value> {
    throttle().await;
    let resp = http().post(format!("{BASE}/oauth/token")).header("User-Agent", UA).form(&form).send().await?;
    let status = resp.status();
    let body: Value = resp.json().await.unwrap_or(Value::Null);
    if !status.is_success() {
        return Err(AniError::Network(format!("Shikimori не выдал токен (HTTP {}). {}", status.as_u16(), js(&body, "error_description"))));
    }
    Ok(body)
}

/// Завершает вход: обмен кода на токен + whoami.
pub async fn exchange_code(code: &str, redirect_uri: &str) -> Result<Account> {
    let s = settings::current();
    if s.shikimori_client_id.is_empty() || s.shikimori_client_secret.is_empty() {
        return Err(AniError::Unsupported("укажите Client ID и Client Secret приложения Shikimori".into()));
    }
    let body = token_request(vec![
        ("grant_type", "authorization_code".into()),
        ("client_id", s.shikimori_client_id),
        ("client_secret", s.shikimori_client_secret),
        ("code", code.trim().to_string()),
        ("redirect_uri", redirect_uri.to_string()),
    ])
    .await?;
    if !store_tokens(&body) {
        return Err(AniError::Parse("в ответе нет access_token".into()));
    }
    let who = request(reqwest::Method::GET, "/api/users/whoami", &[], None, true).await?;
    let user_id = ji(&who, "id");
    if user_id <= 0 {
        sign_out();
        return Err(AniError::Parse("не удалось получить данные аккаунта".into()));
    }
    store().set("shikimori", "user_id", &user_id);
    store().set("shikimori", "nickname", &js(&who, "nickname"));
    Ok(Account { user_id, nickname: js(&who, "nickname") })
}

async fn refresh_if_needed() -> Result<()> {
    let expires = store().get::<u64>("shikimori", "expires_at").unwrap_or(0);
    if expires > now_secs() + 60 {
        return Ok(());
    }
    let Some(refresh) = store().get::<String>("shikimori", "refresh_token") else { return Ok(()) };
    let s = settings::current();
    let body = token_request(vec![
        ("grant_type", "refresh_token".into()),
        ("client_id", s.shikimori_client_id),
        ("client_secret", s.shikimori_client_secret),
        ("refresh_token", refresh),
    ])
    .await?;
    store_tokens(&body);
    Ok(())
}

/// Запрос к API Shikimori. 429 → пауза и до 3 повторов; 5xx → повтор.
pub async fn request(method: reqwest::Method, path: &str, query: &[(&str, String)], json_body: Option<Value>, authorized: bool) -> Result<Value> {
    if authorized {
        refresh_if_needed().await?;
    }
    let mut attempt = 0;
    loop {
        attempt += 1;
        throttle().await;
        let base = if authorized { BASE } else { PUBLIC_API };
        let mut req = http().request(method.clone(), format!("{base}{path}")).query(query).header("User-Agent", UA).header("Accept", "application/json");
        if authorized {
            if let Some(t) = store().get::<String>("shikimori", "access_token") {
                req = req.bearer_auth(t);
            }
        }
        if let Some(b) = &json_body {
            req = req.json(b);
        }
        let resp = req.send().await?;
        let status = resp.status().as_u16();
        if status == 429 && attempt < 4 {
            tokio::time::sleep(Duration::from_secs(2 * attempt)).await;
            continue;
        }
        if status >= 500 && attempt < 3 {
            tokio::time::sleep(Duration::from_millis(800 * attempt)).await;
            continue;
        }
        if !(200..300).contains(&status) {
            return Err(AniError::Http(status));
        }
        return Ok(resp.json().await.unwrap_or(Value::Null));
    }
}

/// Публичный поиск по названию (без авторизации).
pub async fn search_animes(query: &str, limit: u32) -> Result<Vec<ShikiAnime>> {
    let v = request(reqwest::Method::GET, "/api/animes", &[("search", query.to_string()), ("limit", limit.to_string())], None, false).await?;
    Ok(v.as_array().map(|a| a.iter().filter_map(ShikiAnime::from_json).collect()).unwrap_or_default())
}

pub async fn user_by_nickname(nick: &str) -> Result<i64> {
    let path = format!("/api/users/{}", url::form_urlencoded::byte_serialize(nick.as_bytes()).collect::<String>());
    let v = request(reqwest::Method::GET, &path, &[("is_nickname", "1".into())], None, false).await.map_err(|e| match e {
        AniError::Http(404) => AniError::NotFound(format!("пользователь «{nick}» не найден")),
        other => other,
    })?;
    let id = ji(&v, "id");
    if id <= 0 {
        return Err(AniError::NotFound(format!("пользователь «{nick}» не найден")));
    }
    Ok(id)
}

pub async fn anime_rates(user_id: i64, authorized: bool) -> Result<Vec<Value>> {
    let mut out = Vec::new();
    for page in 1..=100u32 {
        let chunk = request(
            reqwest::Method::GET,
            &format!("/api/users/{user_id}/anime_rates"),
            &[("limit", "100".into()), ("page", page.to_string())],
            None,
            authorized,
        )
        .await
        .map_err(|e| match e {
            AniError::Http(403) | AniError::Http(404) => AniError::NotFound("список скрыт или недоступен".into()),
            other => other,
        })?;
        let arr = chunk.as_array().cloned().unwrap_or_default();
        let n = arr.len();
        out.extend(arr);
        if n < 100 {
            break;
        }
    }
    Ok(out)
}

/// Создаёт или обновляет запись списка пользователя.
pub async fn upsert_rate(user_id: i64, anime_id: i64, status: &str, episodes: Option<i64>) -> Result<()> {
    let existing = request(
        reqwest::Method::GET,
        "/api/v2/user_rates",
        &[("user_id", user_id.to_string()), ("target_id", anime_id.to_string()), ("target_type", "Anime".into())],
        None,
        true,
    )
    .await?;
    let mut rate = json!({ "status": status });
    if let Some(e) = episodes {
        rate["episodes"] = json!(e);
    }
    if let Some(id) = existing.as_array().and_then(|a| a.first()).map(|r| ji(r, "id")).filter(|id| *id > 0) {
        request(reqwest::Method::PATCH, &format!("/api/v2/user_rates/{id}"), &[], Some(json!({ "user_rate": rate })), true).await?;
    } else {
        rate["user_id"] = json!(user_id);
        rate["target_id"] = json!(anime_id);
        rate["target_type"] = json!("Anime");
        request(reqwest::Method::POST, "/api/v2/user_rates", &[], Some(json!({ "user_rate": rate })), true).await?;
    }
    Ok(())
}

/// Вход на десктопе: временный loopback-сервер принимает `?code=…` после редиректа.
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub async fn loopback_authorize() -> Result<Account> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let redirect = format!("http://127.0.0.1:{port}/shikimori");
    let url = authorize_url(&redirect);
    open::that(&url).map_err(|e| AniError::Io(e.to_string()))?;
    let accept = tokio::time::timeout(Duration::from_secs(180), listener.accept()).await.map_err(|_| AniError::Cancelled)??;
    let (mut sock, _) = accept;
    let mut buf = vec![0u8; 4096];
    let n = sock.read(&mut buf).await?;
    let req = String::from_utf8_lossy(&buf[..n]).to_string();
    let target = req.lines().next().and_then(|l| l.split_whitespace().nth(1)).unwrap_or("/");
    let parsed = url::Url::parse(&format!("http://127.0.0.1{target}")).map_err(|e| AniError::Parse(e.to_string()))?;
    let code = parsed.query_pairs().find(|(k, _)| k == "code").map(|(_, v)| v.to_string());
    let err = parsed.query_pairs().find(|(k, _)| k == "error").map(|(_, v)| v.to_string());
    let body = "<html><body style='font-family:sans-serif;background:#111;color:#eee'><h3>AniLot</h3><p>Можно закрыть вкладку и вернуться в приложение.</p></body></html>";
    let _ = sock
        .write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes())
        .await;
    match (code, err) {
        (Some(code), _) => exchange_code(&code, &redirect).await,
        (None, Some(e)) => Err(AniError::Network(e)),
        _ => Err(AniError::Cancelled),
    }
}

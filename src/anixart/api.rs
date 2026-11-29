use super::models::*;
use crate::settings::{self, ApiConnection};
use crate::storage::store;
use crate::util::{http, AniError, Result};
use parking_lot::RwLock;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;

pub const BASE_URL: &str = "https://api.anixart.tv";
pub const BASE_URL_ALT: &str = "https://api-s.anixsekai.com";

/// Маршруты API (см. комментарий в mod.rs).
pub mod routes {
    pub fn sign_in() -> String { "auth/signIn".into() }
    pub fn release(id: i64) -> String { format!("release/{id}") }
    pub fn search(page: u32) -> String { format!("search/releases/{page}") }
    pub fn filter(page: u32) -> String { format!("filter/{page}") }
    pub fn discover(kind: &str, page: u32) -> String { format!("discover/{kind}/{page}") }
    pub fn schedule() -> String { "schedule".into() }
    pub fn profile_list(status: i64, page: u32) -> String { format!("profile/list/all/{status}/{page}") }
    pub fn profile_list_add(status: i64, release: i64) -> String { format!("profile/list/add/{status}/{release}") }
    pub fn episode_types(release: i64) -> String { format!("episode/{release}") }
    pub fn episode_sources(release: i64, ty: i64) -> String { format!("episode/{release}/{ty}") }
    pub fn episode_list(release: i64, ty: i64, src: i64) -> String { format!("episode/{release}/{ty}/{src}") }
    pub fn episode_target(release: i64, src: i64, pos: i64) -> String { format!("episode/target/{release}/{src}/{pos}") }
    pub fn episode_watch(release: i64, src: i64, pos: i64) -> String { format!("episode/watch/{release}/{src}/{pos}") }
    pub fn episode_watch_all(release: i64, src: i64) -> String { format!("episode/watch/{release}/{src}") }
}

pub enum Body {
    None,
    Json(Value),
    Form(Vec<(String, String)>),
}

pub struct Api {
    token: RwLock<Option<String>>,
    use_alt: AtomicBool,
}

pub fn api() -> &'static Api {
    static A: OnceLock<Api> = OnceLock::new();
    A.get_or_init(|| {
        let token = store().get::<String>("auth", "token");
        let alt = settings::current().api_connection == ApiConnection::Alternative
            || store().get::<bool>("auth", "use_alt").unwrap_or(false);
        Api { token: RwLock::new(token), use_alt: AtomicBool::new(alt) }
    })
}

impl Api {
    pub fn is_authorized(&self) -> bool {
        self.token.read().is_some()
    }

    pub fn set_token(&self, token: Option<String>) {
        match &token {
            Some(t) => store().set("auth", "token", t),
            None => store().remove("auth", "token"),
        }
        *self.token.write() = token;
    }

    fn base(&self) -> &'static str {
        if self.use_alt.load(Ordering::Relaxed) { BASE_URL_ALT } else { BASE_URL }
    }

    async fn send_once(&self, method: reqwest::Method, base: &str, path: &str, query: &[(&str, String)], body: &Body) -> Result<Value> {
        let mut req = http().request(method, format!("{base}/{path}"));
        let mut q: Vec<(&str, String)> = query.to_vec();
        if let Some(t) = self.token.read().clone() {
            q.push(("token", t));
        }
        req = req.query(&q);
        match body {
            Body::None => {}
            Body::Json(v) => req = req.json(v),
            Body::Form(f) => req = req.form(f),
        }
        let resp = req.send().await?;
        let status = resp.status();
        if !status.is_success() {
            return Err(AniError::Http(status.as_u16()));
        }
        let value: Value = resp.json().await?;
        let code = value.get("code").and_then(|c| c.as_i64()).unwrap_or(0);
        if code != 0 {
            return Err(AniError::Api(code));
        }
        Ok(value)
    }

    /// Запрос с автоматическим переключением между основным и альтернативным подключением.
    pub async fn request(&self, method: reqwest::Method, path: &str, query: &[(&str, String)], body: Body) -> Result<Value> {
        let mode = settings::current().api_connection;
        let first = self.send_once(method.clone(), self.base(), path, query, &body).await;
        match first {
            Err(AniError::Network(_)) | Err(AniError::Http(502..=504)) if mode == ApiConnection::Auto => {
                let flipped = !self.use_alt.load(Ordering::Relaxed);
                let other = if flipped { BASE_URL_ALT } else { BASE_URL };
                match self.send_once(method, other, path, query, &body).await {
                    Ok(v) => {
                        self.use_alt.store(flipped, Ordering::Relaxed);
                        store().set("auth", "use_alt", &flipped);
                        Ok(v)
                    }
                    Err(e) => Err(e),
                }
            }
            other => other,
        }
    }

    async fn get(&self, path: &str) -> Result<Value> {
        self.request(reqwest::Method::GET, path, &[], Body::None).await
    }
    async fn post_json(&self, path: &str, body: Value) -> Result<Value> {
        self.request(reqwest::Method::POST, path, &[], Body::Json(body)).await
    }

    // ───────────── авторизация ─────────────

    pub async fn sign_in(&self, login: &str, password: &str) -> Result<Session> {
        let v = self
            .request(
                reqwest::Method::POST,
                &routes::sign_in(),
                &[],
                Body::Form(vec![("login".into(), login.into()), ("password".into(), password.into())]),
            )
            .await?;
        let token = v.get("profileToken").map(|t| js(t, "token")).unwrap_or_default();
        if token.is_empty() {
            return Err(AniError::Parse("сервер не вернул токен".into()));
        }
        let profile = v.get("profile").cloned().unwrap_or(Value::Null);
        self.set_token(Some(token.clone()));
        let pid = ji(&profile, "id");
        store().set("auth", "profile_id", &pid);
        Ok(Session { token, profile_id: pid, login: js(&profile, "login") })
    }

    pub fn sign_out(&self) {
        self.set_token(None);
        store().remove("auth", "profile_id");
    }

    pub fn my_profile_id(&self) -> i64 {
        store().get::<i64>("auth", "profile_id").unwrap_or(0)
    }

    // ───────────── релизы ─────────────

    pub async fn release(&self, id: i64) -> Result<Release> {
        let v = self.request(reqwest::Method::GET, &routes::release(id), &[("extended_mode", "true".into())], Body::None).await?;
        let r = v.get("release").ok_or_else(|| AniError::NotFound(format!("релиз {id}")))?;
        Ok(Release::from_json(r))
    }

    fn releases_from(v: &Value) -> Vec<Release> {
        v.get("content").and_then(|c| c.as_array()).map(|a| a.iter().map(Release::from_json).collect()).unwrap_or_default()
    }

    pub async fn search(&self, query: &str, page: u32) -> Result<Vec<Release>> {
        let v = self.post_json(&routes::search(page), json!({ "query": query, "searchBy": 0 })).await?;
        Ok(Self::releases_from(&v))
    }

    /// Каталог / лента (фильтр без ограничений, сортировка по умолчанию).
    pub async fn catalog(&self, page: u32) -> Result<Vec<Release>> {
        let body = json!({
            "sort": 0, "status_id": null, "category_id": null, "genres": [], "types": [],
            "profile_list_exclusions": [], "is_genres_exclude_mode_enabled": false
        });
        let v = self.post_json(&routes::filter(page), body).await?;
        Ok(Self::releases_from(&v))
    }

    pub async fn discover(&self, kind: &str, page: u32) -> Result<Vec<Release>> {
        let v = self.post_json(&routes::discover(kind, page), json!({})).await?;
        Ok(Self::releases_from(&v))
    }

    pub async fn schedule(&self) -> Result<Vec<ScheduleDay>> {
        let v = self.get(&routes::schedule()).await?;
        let days = ["monday", "tuesday", "wednesday", "thursday", "friday", "saturday", "sunday"];
        let titles = ["Понедельник", "Вторник", "Среда", "Четверг", "Пятница", "Суббота", "Воскресенье"];
        Ok(days
            .iter()
            .zip(titles)
            .filter_map(|(k, t)| {
                let arr = v.get(*k)?.as_array()?;
                Some(ScheduleDay { day: t.to_string(), items: arr.iter().map(Release::from_json).collect() })
            })
            .collect())
    }

    // ───────────── списки ─────────────

    pub async fn my_list(&self, status: ListStatus, page: u32) -> Result<Vec<Release>> {
        let v = self.get(&routes::profile_list(status as i64, page)).await?;
        Ok(Self::releases_from(&v))
    }

    pub async fn my_list_all(&self, status: ListStatus) -> Result<Vec<Release>> {
        let mut out = Vec::new();
        for page in 0..200u32 {
            let chunk = self.my_list(status, page).await?;
            if chunk.is_empty() {
                break;
            }
            out.extend(chunk);
        }
        Ok(out)
    }

    pub async fn add_to_list(&self, status: ListStatus, release: i64) -> Result<()> {
        self.post_json(&routes::profile_list_add(status as i64, release), json!({})).await.map(|_| ())
    }

    // ───────────── серии ─────────────

    pub async fn episode_types(&self, release: i64) -> Result<Vec<EpisodeType>> {
        let v = self.get(&routes::episode_types(release)).await?;
        Ok(v.get("types")
            .and_then(|t| t.as_array())
            .map(|a| a.iter().map(|t| EpisodeType { id: ji(t, "id"), name: js(t, "name"), episodes_count: ji(t, "episodes_count") }).collect())
            .unwrap_or_default())
    }

    pub async fn episode_sources(&self, release: i64, ty: i64) -> Result<Vec<Source>> {
        let v = self.get(&routes::episode_sources(release, ty)).await?;
        Ok(v.get("sources")
            .and_then(|t| t.as_array())
            .map(|a| a.iter().map(|t| Source { id: ji(t, "id"), name: js(t, "name"), episodes_count: ji(t, "episodes_count") }).collect())
            .unwrap_or_default())
    }

    pub async fn episodes(&self, release: i64, ty: i64, src: i64) -> Result<Vec<Episode>> {
        let v = self.get(&routes::episode_list(release, ty, src)).await?;
        Ok(v.get("episodes")
            .and_then(|t| t.as_array())
            .map(|a| {
                a.iter()
                    .map(|e| Episode { position: ji(e, "position"), name: js(e, "name"), source_id: src, is_watched: jb(e, "is_watched") })
                    .collect()
            })
            .unwrap_or_default())
    }

    /// Ссылка на плеер/поток выбранной серии (то, что оригинал получает через get_episode_target).
    pub async fn episode_target(&self, release: i64, src: i64, pos: i64) -> Result<String> {
        let v = self.get(&routes::episode_target(release, src, pos)).await?;
        let url = v.get("episode").map(|e| js(e, "url")).unwrap_or_default();
        if url.is_empty() {
            return Err(AniError::NotFound("у серии нет ссылки".into()));
        }
        Ok(url)
    }

    pub async fn mark_watched(&self, release: i64, src: i64, pos: i64) -> Result<()> {
        self.get(&routes::episode_watch(release, src, pos)).await.map(|_| ())
    }

    pub async fn mark_source_watched(&self, release: i64, src: i64) -> Result<()> {
        self.get(&routes::episode_watch_all(release, src)).await.map(|_| ())
    }

    /// Тип с наибольшим числом серий + его первый источник — основа для массовой отметки прогресса.
    pub async fn primary_source(&self, release: i64) -> Result<(EpisodeType, Source)> {
        let types = self.episode_types(release).await?;
        let ty = types.into_iter().max_by_key(|t| t.episodes_count).ok_or_else(|| AniError::NotFound("нет озвучек".into()))?;
        let sources = self.episode_sources(release, ty.id).await?;
        let src = sources.into_iter().next().ok_or_else(|| AniError::NotFound("нет источников".into()))?;
        Ok((ty, src))
    }
}

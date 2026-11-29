//! Двусторонняя синхронизация списков и прогресса.
//!
//! * Импорт Shikimori → Anixart: статусы и число просмотренных серий. Для публичного списка
//!   достаточно ника, для собственного скрытого — вход через OAuth.
//! * Экспорт Anixart → Shikimori: те же данные (нужен вход через OAuth).
//!
//! Найденные соответствия запоминаются (`release_map`), синхронизацию можно остановить,
//! по завершении возвращается отчёт со списком проблемных записей.

use super::client as shiki;
use super::matching::{best_release, choose_candidate};
use super::ShikiAnime;
use crate::anixart::api::api;
use crate::anixart::{ji, js, ListStatus, Release};
use crate::settings;
use crate::storage::store;
use crate::util::normalize_title;
use serde_json::Value;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

const RELEASE_MAP: &str = "shiki_release_map_v1"; // MAL ID → ID релиза Anixart
const MAL_MAP: &str = "shikimori_rev"; // ID релиза Anixart → MAL ID (общий с AniSkip)

static RUNNING: AtomicBool = AtomicBool::new(false);
static CANCEL: AtomicBool = AtomicBool::new(false);

pub type ProgressFn = Arc<dyn Fn(String, f64) + Send + Sync>;

#[derive(Clone, Debug, Default)]
pub struct Report {
    pub total: usize,
    pub synced: usize,
    pub progress_synced: usize,
    pub failed: usize,
    pub cancelled: bool,
    pub fatal_error: Option<String>,
    pub problems: Vec<String>,
}

impl Report {
    pub fn summary(&self) -> String {
        if let Some(e) = &self.fatal_error {
            return format!("Ошибка: {e}");
        }
        let mut s = format!(
            "{}Всего записей: {}\nПеренесено: {}\nПрогресс перенесён у: {}\nНе удалось: {}",
            if self.cancelled { "Синхронизация остановлена.\n" } else { "" },
            self.total,
            self.synced,
            self.progress_synced,
            self.failed
        );
        if !self.problems.is_empty() {
            s.push_str("\n\nПроблемные записи:\n");
            for p in self.problems.iter().take(40) {
                s.push_str(&format!("• {p}\n"));
            }
            if self.problems.len() > 40 {
                s.push_str(&format!("… и ещё {}", self.problems.len() - 40));
            }
        }
        s
    }
}

pub fn is_running() -> bool {
    RUNNING.load(Ordering::SeqCst)
}

pub fn cancel() {
    CANCEL.store(true, Ordering::SeqCst);
}

struct RunGuard;
impl RunGuard {
    fn acquire() -> Option<RunGuard> {
        if RUNNING.swap(true, Ordering::SeqCst) {
            return None;
        }
        CANCEL.store(false, Ordering::SeqCst);
        Some(RunGuard)
    }
}
impl Drop for RunGuard {
    fn drop(&mut self) {
        RUNNING.store(false, Ordering::SeqCst);
    }
}

fn cancelled() -> bool {
    CANCEL.load(Ordering::SeqCst)
}

/// «5 серия» → 5; если числа нет, возвращает `fallback`.
pub fn episode_number(name: &str, fallback: i64) -> i64 {
    let digits: String = name.chars().skip_while(|c| !c.is_ascii_digit()).take_while(|c| c.is_ascii_digit()).collect();
    digits.parse().unwrap_or(fallback)
}

fn fatal(msg: impl Into<String>) -> Report {
    Report { fatal_error: Some(msg.into()), ..Default::default() }
}

// ───────────── Shikimori → Anixart ─────────────

async fn release_for_anime(anime: &ShikiAnime) -> Option<i64> {
    let key = anime.id.to_string();
    if let Some(id) = store().get::<i64>(RELEASE_MAP, &key) {
        return Some(id);
    }
    let wanted: Vec<String> = [&anime.name, &anime.russian].iter().map(|n| normalize_title(n)).filter(|n| !n.is_empty()).collect();
    if wanted.is_empty() {
        return None;
    }
    let mut queries: Vec<&String> = Vec::new();
    for q in [&anime.name, &anime.russian] {
        if !q.is_empty() && !queries.contains(&q) {
            queries.push(q);
        }
    }
    let mut best: Option<(i64, i64)> = None; // (score, id)
    for q in queries {
        match api().search(q, 0).await {
            Ok(found) => {
                if let Some((r, score)) = best_release(&found, &wanted, anime.year, anime.episodes) {
                    if best.map(|b| score > b.0).unwrap_or(true) {
                        best = Some((score, r.id));
                    }
                }
            }
            Err(e) => log::warn!("[Shikimori] поиск в Anixart не удался ({q}): {e}"),
        }
        if best.map(|b| b.0 >= 120).unwrap_or(false) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
    let (_, id) = best?;
    store().set(RELEASE_MAP, &key, &id);
    store().set(MAL_MAP, &id.to_string(), &anime.id);
    Some(id)
}

/// Отмечает серии просмотренными. Возвращает число отмеченных.
async fn apply_progress(release_id: i64, watched: i64, completed: bool) -> crate::util::Result<i64> {
    let (ty, src) = api().primary_source(release_id).await?;
    if completed {
        api().mark_source_watched(release_id, src.id).await?;
        return Ok(ty.episodes_count.max(watched));
    }
    let episodes = api().episodes(release_id, ty.id, src.id).await?;
    let mut marked = 0;
    for ep in episodes {
        if cancelled() {
            break;
        }
        if episode_number(&ep.name, ep.position) <= watched && !ep.is_watched {
            api().mark_watched(release_id, src.id, ep.position).await?;
            marked += 1;
        }
    }
    Ok(marked)
}

pub async fn import(nickname: &str, progress: ProgressFn) -> Report {
    let Some(_guard) = RunGuard::acquire() else { return fatal("синхронизация уже выполняется") };
    if !api().is_authorized() {
        return fatal("войдите в аккаунт Anixart");
    }
    let nick = nickname.trim();
    if nick.is_empty() {
        return fatal("введите ник Shikimori");
    }
    settings::update(|s| s.shikimori_last_import_nick = nick.to_string());
    let with_progress = settings::current().shikimori_sync_progress;

    progress(format!("Ищу пользователя {nick}…"), 0.0);
    let own = shiki::account().map(|a| a.nickname.eq_ignore_ascii_case(nick)).unwrap_or(false) && shiki::is_authorized();
    let user_id = if own {
        shiki::account().map(|a| a.user_id).unwrap_or(0)
    } else {
        match shiki::user_by_nickname(nick).await {
            Ok(id) => id,
            Err(e) => return fatal(e.to_string()),
        }
    };
    progress("Загружаю список…".into(), 0.02);
    let rates = match shiki::anime_rates(user_id, own).await {
        Ok(r) => r,
        Err(e) => return fatal(e.to_string()),
    };

    let mut report = Report { total: rates.len(), ..Default::default() };
    for (i, rate) in rates.iter().enumerate() {
        if cancelled() {
            report.cancelled = true;
            break;
        }
        let Some(anime) = rate.get("anime").and_then(ShikiAnime::from_json) else {
            report.failed += 1;
            continue;
        };
        let title = if anime.russian.is_empty() { anime.name.clone() } else { anime.russian.clone() };
        progress(format!("{} / {} — {title}", i + 1, rates.len()), 0.05 + 0.95 * (i as f64 / rates.len().max(1) as f64));

        let Some(status) = ListStatus::from_shikimori(&js(rate, "status")) else {
            report.failed += 1;
            report.problems.push(format!("{title} (неизвестный статус)"));
            continue;
        };
        let Some(release_id) = release_for_anime(&anime).await else {
            report.failed += 1;
            report.problems.push(format!("{title} (не найдено в Anixart)"));
            continue;
        };
        match api().add_to_list(status, release_id).await {
            Ok(()) => {
                report.synced += 1;
                let watched = ji(rate, "episodes");
                let completed = status == ListStatus::Completed;
                if with_progress && (watched > 0 || completed) {
                    match apply_progress(release_id, watched, completed).await {
                        Ok(n) if n > 0 => report.progress_synced += 1,
                        Ok(_) => {}
                        Err(e) => log::warn!("[Shikimori] прогресс «{title}»: {e}"),
                    }
                }
            }
            Err(e) => {
                report.failed += 1;
                report.problems.push(format!("{title} ({e})"));
            }
        }
    }
    finish();
    report
}

// ───────────── Anixart → Shikimori ─────────────

async fn mal_for_release(release: &Release) -> Option<i64> {
    let key = release.id.to_string();
    if let Some(id) = store().get::<i64>(MAL_MAP, &key) {
        return Some(id);
    }
    for q in release.all_titles().into_iter().take(3) {
        if let Ok(cands) = shiki::search_animes(&q, 8).await {
            if let Some(id) = choose_candidate(&cands, &q, release.year_num(), release.episodes_total) {
                store().set(MAL_MAP, &key, &id);
                store().set(RELEASE_MAP, &id.to_string(), &release.id);
                return Some(id);
            }
        }
    }
    None
}

async fn watched_count(release_id: i64) -> Option<i64> {
    let (ty, src) = api().primary_source(release_id).await.ok()?;
    let eps = api().episodes(release_id, ty.id, src.id).await.ok()?;
    let n = eps.iter().filter(|e| e.is_watched).map(|e| episode_number(&e.name, e.position)).max().unwrap_or(0);
    Some(n)
}

pub async fn export(progress: ProgressFn) -> Report {
    let Some(_guard) = RunGuard::acquire() else { return fatal("синхронизация уже выполняется") };
    if !api().is_authorized() {
        return fatal("войдите в аккаунт Anixart");
    }
    let Some(account) = shiki::account().filter(|_| shiki::is_authorized()) else {
        return fatal("подключите аккаунт Shikimori в настройках");
    };
    let with_progress = settings::current().shikimori_sync_progress;

    progress("Загружаю списки Anixart…".into(), 0.0);
    let mut items: Vec<(ListStatus, Release)> = Vec::new();
    for status in ListStatus::ALL {
        if cancelled() {
            return Report { cancelled: true, ..Default::default() };
        }
        match api().my_list_all(status).await {
            Ok(list) => items.extend(list.into_iter().map(|r| (status, r))),
            Err(e) => return fatal(format!("{}: {e}", status.label())),
        }
    }

    let mut report = Report { total: items.len(), ..Default::default() };
    let n = items.len().max(1) as f64;
    for (i, (status, release)) in items.into_iter().enumerate() {
        if cancelled() {
            report.cancelled = true;
            break;
        }
        let title = release.display_title();
        progress(format!("{} / {} — {title}", i + 1, report.total), 0.05 + 0.95 * (i as f64 / n));

        let Some(mal) = mal_for_release(&release).await else {
            report.failed += 1;
            report.problems.push(format!("{title} (не найдено в Shikimori)"));
            continue;
        };
        let mut episodes: Option<i64> = None;
        if with_progress {
            episodes = match status {
                ListStatus::Completed if release.episodes_total > 0 => Some(release.episodes_total),
                ListStatus::Planned => None,
                _ => watched_count(release.id).await,
            };
        }
        match shiki::upsert_rate(account.user_id, mal, status.shikimori(), episodes).await {
            Ok(()) => {
                report.synced += 1;
                if episodes.map(|e| e > 0).unwrap_or(false) {
                    report.progress_synced += 1;
                }
            }
            Err(e) => {
                report.failed += 1;
                report.problems.push(format!("{title} ({e})"));
            }
        }
    }
    finish();
    report
}

fn finish() {
    settings::update(|_| {});
    store().set("shikimori", "last_sync", &crate::util::now_secs());
}

pub fn last_sync_secs() -> Option<u64> {
    store().get::<u64>("shikimori", "last_sync")
}

#[allow(dead_code)]
fn _unused(_: &Value) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn episode_numbers_from_names() {
        assert_eq!(episode_number("5 серия", 1), 5);
        assert_eq!(episode_number("Серия 12", 1), 12);
        assert_eq!(episode_number("Спецвыпуск", 7), 7);
    }

    #[test]
    fn report_summary() {
        let r = Report { total: 3, synced: 2, failed: 1, problems: vec!["X".into()], ..Default::default() };
        let s = r.summary();
        assert!(s.contains("Всего записей: 3"));
        assert!(s.contains("• X"));
        assert!(fatal("e").summary().starts_with("Ошибка"));
    }
}

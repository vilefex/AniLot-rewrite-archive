//! Сопоставление аниме между сервисами. Два направления:
//! * Shikimori → Anixart: оценка релизов Anixart (`score_release`, порог 90);
//! * Anixart → Shikimori / AniSkip: выбор записи Shikimori (`choose_candidate`) — при неоднозначности
//!   результат НЕ выбирается случайно.

use super::ShikiAnime;
use crate::anixart::Release;
use crate::util::normalize_title;

pub const ACCEPT_SCORE: i64 = 90;

pub fn normalized_titles(r: &Release) -> Vec<String> {
    r.all_titles().iter().map(|t| normalize_title(t)).filter(|t| !t.is_empty()).collect()
}

/// Оценка соответствия релиза Anixart записи Shikimori.
/// точное название — 100, вхождение (≥ 6 символов) — 40; год: +30 / −60; серии: +20 / −10.
pub fn score_release(release: &Release, wanted: &[String], year: i64, episodes: i64) -> i64 {
    let mut exact = false;
    let mut contains = false;
    for cand in normalized_titles(release) {
        for want in wanted {
            if &cand == want {
                exact = true;
            } else if cand.chars().count() >= 6 && want.chars().count() >= 6 && (cand.contains(want.as_str()) || want.contains(cand.as_str())) {
                contains = true;
            }
        }
    }
    let mut score = if exact { 100 } else if contains { 40 } else { 0 };
    if score == 0 {
        return 0;
    }
    let ry = release.year_num();
    if year > 0 && ry > 0 {
        score += if year == ry { 30 } else { -60 };
    }
    if episodes > 0 && release.episodes_total > 0 {
        score += if release.episodes_total == episodes { 20 } else { -10 };
    }
    score
}

/// Лучший релиз Anixart среди найденных (None, если ни один не набрал порог).
pub fn best_release<'a>(found: &'a [Release], wanted: &[String], year: i64, episodes: i64) -> Option<(&'a Release, i64)> {
    found
        .iter()
        .map(|r| (r, score_release(r, wanted, year, episodes)))
        .filter(|(_, s)| *s >= ACCEPT_SCORE)
        .max_by_key(|(_, s)| *s)
}

/// Выбор записи Shikimori для заданного названия, года и числа серий.
pub fn choose_candidate(candidates: &[ShikiAnime], query: &str, year: i64, episodes_total: i64) -> Option<i64> {
    let q = normalize_title(query);
    if q.is_empty() {
        return None;
    }
    let mut pool: Vec<&ShikiAnime> = candidates
        .iter()
        .filter(|c| [&c.name, &c.russian].iter().any(|n| normalize_title(n) == q))
        .collect();
    if pool.is_empty() {
        return None;
    }
    if pool.len() > 1 && year > 0 {
        let by_year: Vec<&ShikiAnime> = pool.iter().copied().filter(|c| c.year == year).collect();
        if !by_year.is_empty() {
            pool = by_year;
        }
    }
    if pool.len() > 1 && episodes_total > 0 {
        let by_eps: Vec<&ShikiAnime> = pool.iter().copied().filter(|c| c.episodes == episodes_total).collect();
        if !by_eps.is_empty() {
            pool = by_eps;
        }
    }
    // Если год известен с обеих сторон и не совпал — это другой сезон.
    if pool.len() == 1 {
        let c = pool[0];
        if year > 0 && c.year > 0 && c.year != year {
            return None;
        }
        return Some(c.id);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn release(title: &str, year: &str, eps: i64) -> Release {
        Release { id: 1, title_original: title.into(), year: year.into(), episodes_total: eps, ..Default::default() }
    }
    fn shiki(id: i64, name: &str, year: i64, eps: i64) -> ShikiAnime {
        ShikiAnime { id, name: name.into(), russian: String::new(), year, episodes: eps }
    }

    #[test]
    fn exact_match_with_year_and_episodes_is_accepted() {
        let r = release("Cowboy Bebop", "1998", 26);
        let s = score_release(&r, &[normalize_title("Cowboy Bebop")], 1998, 26);
        assert_eq!(s, 150);
        assert!(s >= ACCEPT_SCORE);
    }

    #[test]
    fn wrong_year_is_rejected() {
        let r = release("Cowboy Bebop", "1998", 26);
        assert!(score_release(&r, &[normalize_title("Cowboy Bebop")], 2005, 26) < ACCEPT_SCORE);
    }

    #[test]
    fn contains_alone_is_not_enough() {
        let r = release("Naruto Shippuden", "2007", 500);
        assert!(score_release(&r, &[normalize_title("Naruto")], 0, 0) < ACCEPT_SCORE);
    }

    #[test]
    fn candidate_unique() {
        let c = vec![shiki(1, "Gintama", 2006, 201), shiki(2, "Gintama'", 2011, 51)];
        assert_eq!(choose_candidate(&c, "Gintama", 2006, 201), Some(1));
    }

    #[test]
    fn candidate_ambiguous_returns_none() {
        let c = vec![shiki(1, "Title", 2010, 12), shiki(2, "Title", 2010, 12)];
        assert_eq!(choose_candidate(&c, "Title", 2010, 12), None);
    }

    #[test]
    fn candidate_year_mismatch_returns_none() {
        let c = vec![shiki(1, "Title", 2010, 12)];
        assert_eq!(choose_candidate(&c, "Title", 2015, 12), None);
    }
}

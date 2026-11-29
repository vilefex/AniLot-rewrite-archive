//! Модели Anixart. Разбор намеренно «мягкий»: API не гарантирует типы полей.

use serde_json::Value;

pub fn js(v: &Value, k: &str) -> String {
    match v.get(k) {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::Bool(b)) => b.to_string(),
        _ => String::new(),
    }
}
pub fn ji(v: &Value, k: &str) -> i64 {
    match v.get(k) {
        Some(Value::Number(n)) => n.as_i64().unwrap_or_else(|| n.as_f64().unwrap_or(0.0) as i64),
        Some(Value::String(s)) => s.trim().parse().unwrap_or(0),
        _ => 0,
    }
}
pub fn jf(v: &Value, k: &str) -> f64 {
    match v.get(k) {
        Some(Value::Number(n)) => n.as_f64().unwrap_or(0.0),
        Some(Value::String(s)) => s.trim().parse().unwrap_or(0.0),
        _ => 0.0,
    }
}
pub fn jb(v: &Value, k: &str) -> bool {
    match v.get(k) {
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_i64().unwrap_or(0) != 0,
        _ => false,
    }
}

/// Списки пользователя (значения совпадают с Profile::ListStatus оригинала).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ListStatus {
    Watching = 1,
    Planned = 2,
    Completed = 3,
    OnHold = 4,
    Dropped = 5,
}

impl ListStatus {
    pub const ALL: [ListStatus; 5] =
        [ListStatus::Watching, ListStatus::Planned, ListStatus::Completed, ListStatus::OnHold, ListStatus::Dropped];

    pub fn from_i64(n: i64) -> Option<ListStatus> {
        Self::ALL.into_iter().find(|s| *s as i64 == n)
    }
    pub fn label(self) -> &'static str {
        match self {
            ListStatus::Watching => "Смотрю",
            ListStatus::Planned => "В планах",
            ListStatus::Completed => "Просмотрено",
            ListStatus::OnHold => "Отложено",
            ListStatus::Dropped => "Брошено",
        }
    }
    pub fn shikimori(self) -> &'static str {
        match self {
            ListStatus::Watching => "watching",
            ListStatus::Planned => "planned",
            ListStatus::Completed => "completed",
            ListStatus::OnHold => "on_hold",
            ListStatus::Dropped => "dropped",
        }
    }
    pub fn from_shikimori(s: &str) -> Option<ListStatus> {
        match s {
            "planned" => Some(ListStatus::Planned),
            "watching" | "rewatching" => Some(ListStatus::Watching),
            "completed" => Some(ListStatus::Completed),
            "on_hold" => Some(ListStatus::OnHold),
            "dropped" => Some(ListStatus::Dropped),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct Release {
    pub id: i64,
    pub title_ru: String,
    pub title_original: String,
    pub title_alt: String,
    pub description: String,
    pub image: String,
    pub year: String,
    pub episodes_total: i64,
    pub episodes_released: i64,
    pub status: String,
    pub category: String,
    pub genres: String,
    pub grade: f64,
    pub list_status: i64,
    pub is_favorite: bool,
}

impl Release {
    pub fn from_json(v: &Value) -> Release {
        Release {
            id: ji(v, "id"),
            title_ru: js(v, "title_ru"),
            title_original: js(v, "title_original"),
            title_alt: js(v, "title_alt"),
            description: js(v, "description"),
            image: js(v, "image"),
            year: js(v, "year"),
            episodes_total: ji(v, "episodes_total"),
            episodes_released: ji(v, "episodes_released"),
            status: v.get("status").map(|s| js(s, "name")).unwrap_or_default(),
            category: v.get("category").map(|s| js(s, "name")).unwrap_or_default(),
            genres: js(v, "genres"),
            grade: jf(v, "grade"),
            list_status: ji(v, "profile_list_status"),
            is_favorite: jb(v, "is_favorite"),
        }
    }

    pub fn display_title(&self) -> String {
        if !self.title_ru.is_empty() {
            self.title_ru.clone()
        } else {
            self.title_original.clone()
        }
    }

    /// Все названия для сопоставления (оригинал, русское, альтернативные через `;` `/` `|`).
    pub fn all_titles(&self) -> Vec<String> {
        let mut out = Vec::new();
        for t in [&self.title_original, &self.title_ru] {
            if !t.is_empty() {
                out.push(t.clone());
            }
        }
        if !self.title_alt.is_empty() {
            out.push(self.title_alt.clone());
            out.extend(self.title_alt.split([';', '/', '|']).map(|s| s.trim().to_string()).filter(|s| !s.is_empty()));
        }
        out
    }

    pub fn year_num(&self) -> i64 {
        self.year.trim().parse().unwrap_or(0)
    }
}

#[derive(Clone, Debug, Default)]
pub struct EpisodeType {
    pub id: i64,
    pub name: String,
    pub episodes_count: i64,
}

#[derive(Clone, Debug, Default)]
pub struct Source {
    pub id: i64,
    pub name: String,
    pub episodes_count: i64,
}

#[derive(Clone, Debug, Default)]
pub struct Episode {
    pub position: i64,
    pub name: String,
    pub source_id: i64,
    pub is_watched: bool,
}

#[derive(Clone, Debug, Default)]
pub struct ScheduleDay {
    pub day: String,
    pub items: Vec<Release>,
}

#[derive(Clone, Debug, Default)]
pub struct Session {
    pub token: String,
    pub profile_id: i64,
    pub login: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn lenient_parsing() {
        let v = json!({"id": "42", "title_ru": "Тест", "year": 2020, "episodes_total": 12.0, "status": {"name": "Вышел"}});
        let r = Release::from_json(&v);
        assert_eq!(r.id, 42);
        assert_eq!(r.year, "2020");
        assert_eq!(r.episodes_total, 12);
        assert_eq!(r.status, "Вышел");
    }

    #[test]
    fn status_mapping_roundtrip() {
        for s in ListStatus::ALL {
            assert_eq!(ListStatus::from_shikimori(s.shikimori()), Some(s));
            assert_eq!(ListStatus::from_i64(s as i64), Some(s));
        }
        assert_eq!(ListStatus::from_shikimori("rewatching"), Some(ListStatus::Watching));
    }

    #[test]
    fn alt_titles_split() {
        let r = Release { title_alt: "A; B / C".into(), ..Default::default() };
        assert_eq!(r.all_titles(), vec!["A; B / C", "A", "B", "C"]);
    }
}

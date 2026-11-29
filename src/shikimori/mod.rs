//! Интеграция с Shikimori: публичный поиск (сопоставление MAL ID для AniSkip),
//! OAuth2, импорт Shikimori → Anixart и экспорт Anixart → Shikimori.

pub mod client;
pub mod matching;
pub mod sync;

#[derive(Clone, Debug, Default)]
pub struct ShikiAnime {
    /// Идентификатор Shikimori == MAL ID.
    pub id: i64,
    pub name: String,
    pub russian: String,
    pub year: i64,
    pub episodes: i64,
}

impl ShikiAnime {
    pub fn from_json(v: &serde_json::Value) -> Option<ShikiAnime> {
        let id = crate::anixart::ji(v, "id");
        if id <= 0 {
            return None;
        }
        let aired = crate::anixart::js(v, "aired_on");
        Some(ShikiAnime {
            id,
            name: crate::anixart::js(v, "name"),
            russian: crate::anixart::js(v, "russian"),
            year: aired.get(..4).and_then(|y| y.parse().ok()).unwrap_or(0),
            episodes: crate::anixart::ji(v, "episodes"),
        })
    }
}

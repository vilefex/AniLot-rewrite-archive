//! Клиент API Anixart.
//!
//! ВАЖНО: в оригинальном AniLot API подключён бинарным `libanixart.xcframework`, его исходников
//! в репозитории нет. Маршруты ниже собраны из использования API в исходниках AniLot
//! (get_release, get_episode_target, add_watched_episode, release_search, my_profile_list,
//! add_release_to_profile_list) и публичных описаний REST-интерфейса Anixart. Все пути вынесены
//! в модуль `routes`, чтобы их можно было поправить в одном месте.

pub mod api;
pub mod models;

pub use api::Api;
pub use models::*;

//! AniLot — неофициальный клиент Anixart на Rust + Slint.
//!
//! Вся бизнес-логика (API, потоки, AniSkip, Shikimori, загрузки, хранение) — на Rust.
//! Платформенный код минимален: Objective-C мост AVFoundation (macOS/iOS) и Kotlin-мост
//! Media3 (Android) используются только для нативного видеовывода и системных вызовов.

pub mod anixart;
pub mod app;
pub mod aniskip;
pub mod downloads;
pub mod images;
pub mod player;
pub mod settings;
pub mod shikimori;
pub mod storage;
pub mod streams;
pub mod subtitles;
pub mod updates;
pub mod util;

pub mod ui {
    slint::include_modules!();
}

/// Точка входа Android (NativeActivity через android-activity).
#[cfg(target_os = "android")]
#[no_mangle]
fn android_main(app: slint::android::AndroidApp) {
    if let Some(path) = app.internal_data_path() {
        std::env::set_var("ANILOT_DATA_DIR", path);
    }
    slint::android::init(app).expect("slint android init");
    app::run().expect("AniLot завершился с ошибкой");
}

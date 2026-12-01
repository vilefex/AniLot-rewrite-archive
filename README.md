# AniLot (Rust + Slint)

Неофициальный клиент Anixart с встроенным нативным плеером, AniSkip и двусторонней синхронизацией Shikimori.
Полное переписывание [vilefex/AniLot](https://github.com/vilefex/AniLot) (Objective-C/UIKit) на **Rust + Slint** для
**Windows · Linux · macOS · Android · iOS**.

> AniLot не является официальным приложением Anixart или Shikimori. Лицензия — MIT (см. `LICENSE`).

## Статус проверки

Проверено в Linux-песочнице (Rust stable, Slint 1.19):

* `cargo check` и `cargo test --lib` — **52 теста проходят**; интерфейс компилируется и запускается (проверено под Xvfb: экран входа и лента с постерами).
* **Живые запросы** (`cargo test --test live -- --ignored`): Anixart (каталог, поиск, расписание, релиз, типы/источники/серии, ссылка серии),
  Kodik (iframe → ftor → три HLS-потока, манифест `#EXTM3U`), Shikimori (поиск + выбор кандидата), AniSkip (метки + кэш), GitHub Releases, загрузка изображений (HTTPS Upgrade + Direct).
* **Плеер libmpv** (`cargo test --test mpv_smoke -- --ignored`): кадры RGBA внутри процесса, seek, пауза, старт с позиции; воспроизведение живого HLS Kodik.
* Типы модулей Android (JNI) и Apple (FFI) проверены `cargo check` на хосте.

**Не проверено** (нужны соответствующие ОС/устройства): сборка и запуск на Windows, macOS, iOS и Android, Objective-C мост AVFoundation,
Kotlin-мост Media3, GitHub Actions workflow, OAuth Shikimori, вход в аккаунт Anixart, синхронизация списков, загрузки HLS целиком, Sibnet и Libria на живых данных.
Подробности — в [`docs/FEATURE_MAP.md`](docs/FEATURE_MAP.md#статус-проверки).

## Архитектура

```
src/
  app.rs            связка Slint ↔ логика (колбэки, таймер плеера, потоки данных)
  anixart/          клиент API Anixart (маршруты в одном модуле `routes`), модели
  images/           HTTPS Upgrade → Direct → Proxy → Alternative → резервные CDN, память + диск, лимит параллелизма
  streams/          адаптеры источников: Libria, Sibnet, Kodik/Aniqit, Direct MP4/HLS, универсальный iframe
  subtitles.rs      WebVTT / SRT / ASS, поиск дорожек в страницах
  aniskip.rs        MAL ID через Shikimori → метки OP/ED/Recap, кэш с TTL, логика автопропуска
  shikimori/        OAuth2, лимиты, сопоставление, импорт и экспорт, отчёт, отмена
  downloads.rs      MP4 и HLS (плейлист + сегменты + ключи), локальный index.m3u8
  player/           общий трейт PlayerBackend + libmpv / AVFoundation / Media3
  settings.rs, storage.rs   настройки и атомарное JSON-хранилище с резервной копией
  updates.rs        проверка GitHub Releases
ui/app.slint        весь интерфейс (один для всех ОС)
platform/apple/     Objective-C мост AVFoundation (только нативный видеовывод и openURL)
android/            Kotlin-мост Media3 + манифест (NativeActivity) и Gradle-проект
.github/workflows/  сборка всех пяти платформ и релиз
```

### Встроенный плеер

Видео рисуется **внутри окна** Slint: бэкенд отдаёт RGBA-кадры, UI показывает их как `Image`.
Никаких WebView и отдельных окон.

| ОС | Движок | Как получаем кадры |
|---|---|---|
| Windows / Linux | libmpv (подгружается через `libloading`, сборка не требует libmpv) | software render API (`vo=libmpv`, `rgb0`) |
| macOS / iOS | AVFoundation (`AVPlayer`) | `AVPlayerItemVideoOutput` → BGRA → RGBA |
| Android | Media3 / ExoPlayer | `ImageReader` Surface → direct `ByteBuffer` через JNI |

Общий интерфейс: `player::PlayerBackend` (`load / play / pause / seek / set_rate / set_volume / stop / state / poll_frame`).
Заголовки источника (Referer, User-Agent) передаются в каждый бэкенд. Субтитры рисует Rust-слой единообразно на всех ОС.

> Компромисс: программная передача кадров через CPU проще и одинакова на всех ОС, но тяжелее, чем прямой GPU-вывод.
> Кадр ограничен 1280×720. Для 4K/HDR позже стоит перейти на GL-текстуры через `set_rendering_notifier` Slint.

### Изображения

Стратегии: **Direct** → **Proxy** (шаблон `{url}` в настройках) → **Alternative** (зеркала `anixmirai.com`, `anixsekai.com` для доменов Anixart) →
**images.weserv.nl** → **wsrv.nl** (с перекодированием в JPEG). Режим **Auto** переключается сам; успешная стратегия запоминается для хоста
и сбрасывается, если перестала работать. Кэш: память (48 МБ) + диск (лимит из настроек), до 6 параллельных загрузок.

## Сборка

```bash
# десктоп
cargo run --release
# тесты логики (без UI)
cargo test --lib
```

* **Linux**: `libfontconfig1-dev libxkbcommon-dev libwayland-dev libxcb-shape0-dev libxcb-xfixes0-dev libgl1-mesa-dev`; для плеера — `libmpv2`.
* **Windows**: положите `libmpv-2.dll` рядом с `AniLot.exe` (CI кладёт его в `.zip`).
* **macOS/iOS**: Xcode Command Line Tools (компилируется `platform/apple/anilot_av.m`).
* **Android**: для текущего `skia-bindings 0.157.0` требуется Android NDK r30
  (`30.0.16248370`) и API 26+. NDK r27/r29 не содержат нужную реализацию `__hash_memory`
  в `libc++_static.a`, из-за чего Skia prebuilt оставляет неразрешённый символ.
  rust-skia для Android линкует `c++_static` и `c++abi` из NDK; отдельный
  `libc++_shared.so` добавлять не нужно. CI проверяет отсутствие неразрешённого символа
  в `libanilot.so` и уже собранном APK для ARM64 и x86_64.
  (32-bit ARM исключён: текущий rust-skia не поддерживает этот Android target).
  Задайте `ANDROID_NDK` и target-specific `CC_*/CXX_*` на NDK Clang wrappers, затем выполните
  `cargo ndk --platform 26 -t arm64-v8a -t x86_64 -o android/app/src/main/jniLibs build --release --lib --no-default-features --features android`
  и `gradle -p android assembleRelease`. CI делает эту настройку автоматически.

## Релизы (GitHub Actions)

`.github/workflows/anilot.yml` собирает: Windows `.exe` (+ `.zip` с libmpv), Linux `.tar.gz` и `.tar.zst` (проверка, что внутри настоящий ELF),
macOS Universal `.dmg` (arm64 + x86_64 через `lipo`, ad-hoc подпись), Android `.apk` (подписан), iOS `.ipa` (**без подписи**, как и в оригинале).
Релиз публикуется по тегу `anilot-N` или вручную (`workflow_dispatch` с `release_tag`).
Для постоянной подписи Android задайте секреты `ANDROID_KEYSTORE_BASE64` и `ANDROID_KEYSTORE_PASSWORD` (alias `anilot`).

## Shikimori

1. Создайте приложение на `shikimori.io/oauth/applications`.
2. На десктопе добавьте Redirect URI `http://127.0.0.1` (порт выбирается динамически; если Shikimori требует точный адрес — используйте ручной ввод кода:
   `urn:ietf:wg:oauth:2.0:oob`). На мобильных платформах используется только ручной ввод кода.
3. Введите Client ID / Secret в настройках → «Подключить».
4. Импорт по нику не требует авторизации для публичных списков; экспорт требует OAuth.

## Лицензии

Код — MIT (авторство оригинала сохранено в `LICENSE`). Внешние зависимости: Slint (GPLv3 / Royalty-free / коммерческая — выберите подходящую
для вашего случая распространения!), libmpv (LGPL/GPL в зависимости от сборки), Media3 (Apache-2.0), reqwest/tokio/serde и др. (MIT/Apache-2.0).

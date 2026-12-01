//! Живые проверки внешних сервисов (нужен интернет). Запуск:
//!   cargo test --test live -- --ignored --nocapture
use anilot::shikimori::{client as shiki, matching::choose_candidate};

fn tmp_data() {
    let d = std::env::temp_dir().join(format!("anilot-live-{}", std::process::id()));
    std::fs::create_dir_all(&d).unwrap();
    std::env::set_var("ANILOT_DATA_DIR", d);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "сеть"]
async fn shikimori_search_and_candidate_choice() {
    tmp_data();
    let c = shiki::search_animes("Cowboy Bebop", 8).await.expect("поиск Shikimori");
    println!("кандидатов: {}", c.len());
    assert!(!c.is_empty());
    assert_eq!(choose_candidate(&c, "Cowboy Bebop", 1998, 26), Some(1));
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "сеть"]
async fn aniskip_markers() {
    tmp_data();
    let m = anilot::aniskip::fetch_markers(1, 1).await;
    println!("AniSkip MAL=1 ep=1 → {m:?}");
    // повторный вызов должен прийти из кэша и дать тот же результат
    let again = anilot::aniskip::fetch_markers(1, 1).await;
    assert_eq!(format!("{m:?}"), format!("{again:?}"));
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "сеть"]
async fn github_update_check() {
    tmp_data();
    let u = anilot::updates::check().await.expect("GitHub API");
    println!("последний релиз: {} (номер {}, новее: {})", u.tag, u.number, u.is_newer);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "сеть"]
async fn image_loader_https_upgrade_and_decode() {
    tmp_data();
    let img = anilot::images::loader()
        .fetch_rgba("http://raw.githubusercontent.com/vilefex/AniLot/master/repo/app_icon.jpg", 256)
        .await
        .expect("загрузка изображения");
    println!("{}x{}", img.width, img.height);
    assert!(img.width > 0 && img.rgba.len() == (img.width * img.height * 4) as usize);
    // запомненная стратегия для хоста
    let s: Option<String> = anilot::storage::store().get("image_strategy", "raw.githubusercontent.com");
    println!("стратегия: {s:?}");
    assert_eq!(s.as_deref(), Some("direct"));
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "сеть"]
async fn anixart_lists_search_schedule() {
    tmp_data();
    let api = anilot::anixart::api::api();
    let catalog = api.catalog(0).await.expect("filter");
    println!("каталог: {}", catalog.len());
    assert!(!catalog.is_empty() && catalog[0].id > 0 && !catalog[0].image.is_empty());
    let found = api.search("cowboy bebop", 0).await.expect("search");
    assert!(!found.is_empty());
    let days = api.schedule().await.expect("schedule");
    println!("дней в расписании: {}", days.len());
    assert!(!days.is_empty());
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "сеть"]
async fn anixart_release_episodes_and_kodik_stream() {
    tmp_data();
    let api = anilot::anixart::api::api();
    let r = api.release(1).await.expect("release");
    println!("релиз: {} / {} ({})", r.title_ru, r.title_original, r.year);
    assert_eq!(r.id, 1);
    assert!(!r.title_ru.is_empty() && r.episodes_total > 0);
    let (ty, src) = api.primary_source(1).await.expect("type+source");
    println!("озвучка: {} · источник: {}", ty.name, src.name);
    let eps = api.episodes(1, ty.id, src.id).await.expect("episodes");
    assert!(eps.len() > 1);
    let target = api.episode_target(1, src.id, 1).await.expect("target");
    println!("target: {target}");
    let resolved = anilot::streams::Registry::standard().resolve(&target).await.expect("resolve stream");
    println!("адаптер: {}, потоков: {}", resolved.adapter, resolved.streams.len());
    for s in &resolved.streams {
        println!("  {} {:?} {}", s.quality, s.kind, s.url);
    }
    let best = resolved.streams.first().expect("хотя бы один поток");
    let mut req = reqwest::Client::new().get(&best.url).header("Range", "bytes=0-2047");
    for (k, v) in &best.headers {
        req = req.header(k.as_str(), v.as_str());
    }
    let resp = req.send().await.expect("запрос потока");
    let status = resp.status();
    let body = resp.text().await.unwrap_or_default();
    println!("поток → HTTP {status}, начало: {:?}", body.chars().take(40).collect::<String>());
    assert!(status.is_success());
    assert!(body.starts_with("#EXTM3U") || status.as_u16() == 206);
}

/// Реальная загрузка серии (HLS Kodik): проверяет, что сегменты скачиваются, плейлист переписывается,
/// а запись переходит в статус «готово». Самое лёгкое качество — чтобы тест шёл быстрее.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "сеть"]
async fn kodik_episode_download_finishes() {
    use anilot::downloads::{self, DlStatus};
    tmp_data();
    let api = anilot::anixart::api::api();
    let (_ty, src) = api.primary_source(1).await.expect("type+source");
    let target = api.episode_target(1, src.id, 1).await.expect("target");
    let resolved = anilot::streams::Registry::standard().resolve(&target).await.expect("resolve stream");
    let stream = resolved.streams.last().cloned().expect("поток");
    println!("качаем {} {:?} {}", stream.quality, stream.kind, stream.url);
    let id = downloads::start(
        downloads::Request { release_id: 1, release_title: "test".into(), episode_title: "1".into(), position: 1, source_id: src.id, stream },
        std::sync::Arc::new(|e: downloads::DownloadEntry| println!("  {:?} {:.0}% {} байт {}", e.status, e.progress * 100.0, e.bytes, e.error)),
    );
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(480);
    loop {
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        let e = downloads::get(&id).expect("запись");
        match e.status {
            DlStatus::Done => {
                println!("готово: {} ({} байт)", e.path, e.bytes);
                assert!(std::path::Path::new(&e.path).exists());
                assert!(e.bytes > 100_000);
                break;
            }
            DlStatus::Failed | DlStatus::Cancelled => panic!("загрузка не удалась: {}", e.error),
            _ => {}
        }
        assert!(std::time::Instant::now() < deadline, "таймаут теста");
    }
}

//! Дымовой тест libmpv-бэкенда. Запуск:
//!   ANILOT_TEST_VIDEO=/path/to/video.mp4 cargo test --test mpv_smoke -- --ignored --nocapture
#![cfg(not(any(target_os = "android", target_os = "ios", target_os = "macos")))]

use anilot::player::{mpv::MpvBackend, MediaSource, PlayerBackend};
use std::time::Duration;

#[test]
#[ignore = "нужны libmpv и тестовое видео"]
fn renders_frames_seeks_and_reports_state() {
    let path = std::env::var("ANILOT_TEST_VIDEO").expect("ANILOT_TEST_VIDEO");
    let mut p = MpvBackend::new().expect("libmpv должен загрузиться");
    p.load(&MediaSource { url: path, start: 0.0, ..Default::default() }).expect("load");

    let mut frame = None;
    let mut state = p.state();
    for _ in 0..200 {
        std::thread::sleep(Duration::from_millis(50));
        state = p.state();
        if let Some(f) = p.poll_frame() {
            frame = Some(f);
            if state.position > 0.3 {
                break;
            }
        }
    }
    let f = frame.expect("не получили ни одного кадра");
    println!("кадр {}x{}, позиция {:.2}, длительность {:.2}", f.width, f.height, state.position, state.duration);
    assert_eq!(f.rgba.len(), (f.width * f.height * 4) as usize);
    assert!(f.rgba.chunks_exact(4).all(|px| px[3] == 255), "альфа должна быть 255");
    assert!(f.rgba.chunks_exact(4).any(|px| px[0] > 20 || px[1] > 20 || px[2] > 20), "кадр целиком чёрный");
    assert!(state.duration > 1.0, "длительность не определена");

    p.seek(1.5);
    std::thread::sleep(Duration::from_millis(600));
    let s = p.state();
    println!("после seek: {:.2}", s.position);
    assert!(s.position >= 1.3, "seek не сработал: {}", s.position);

    p.pause();
    std::thread::sleep(Duration::from_millis(300));
    assert!(p.state().paused);
    p.set_rate(2.0);
    p.stop();
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "нужны libmpv и интернет"]
async fn plays_live_hls_stream_from_anixart() {
    let d = std::env::temp_dir().join(format!("anilot-mpv-live-{}", std::process::id()));
    std::fs::create_dir_all(&d).unwrap();
    std::env::set_var("ANILOT_DATA_DIR", d);
    let api = anilot::anixart::api::api();
    let (_, src) = api.primary_source(1).await.expect("источник");
    let target = api.episode_target(1, src.id, 1).await.expect("target");
    let resolved = anilot::streams::Registry::standard().resolve(&target).await.expect("resolve");
    let stream = anilot::streams::pick_quality(&resolved.streams, "360").expect("поток").clone();
    println!("играем {} {}", stream.quality, stream.url);

    let frame = tokio::task::spawn_blocking(move || {
        let mut p = MpvBackend::new().expect("libmpv");
        p.load(&MediaSource { url: stream.url, headers: stream.headers, start: 30.0 }).expect("load");
        let mut frame = None;
        let mut last = p.state();
        for _ in 0..300 {
            std::thread::sleep(Duration::from_millis(50));
            last = p.state();
            if let Some(f) = p.poll_frame() {
                frame = Some(f);
                if last.position > 30.5 {
                    break;
                }
            }
        }
        println!("позиция {:.2} / {:.2}, ошибка: {:?}", last.position, last.duration, last.error);
        assert!(last.error.is_none());
        assert!(last.position >= 30.0, "старт с запомненной позиции не сработал");
        p.stop();
        frame
    })
    .await
    .unwrap();
    let f = frame.expect("кадр из живого HLS");
    println!("кадр {}x{}", f.width, f.height);
    assert!(f.rgba.chunks_exact(4).any(|px| px[0] > 15 || px[1] > 15 || px[2] > 15));
}

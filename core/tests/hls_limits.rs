//! HLS 与普通 HTTP 任务共用同一份全局限速预算。
//!
//! 之前只验证过「FTP + HTTP」共用一个预算，HLS 逐块调用限速器但没有总速率压测。
//! 这里让一个 HLS 任务和一个单流 HTTP 任务同时跑，全局限额 128 KiB/s，
//! 总数据 768 KiB：若 HLS 自己另算一份预算，耗时会明显短于 6 秒。

use axum::body::Body;
use axum::extract::State;
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Router;
use felldl_core::engine::Engine;
use felldl_core::model::TaskState;
use felldl_core::AddTaskRequest;
use std::sync::Arc;
use std::time::Duration;

type HlsState = (Arc<Vec<Vec<u8>>>, Arc<String>, Arc<Vec<u8>>);

async fn serve(
    axum::extract::Path(name): axum::extract::Path<String>,
    headers: HeaderMap,
    State((segs, playlist, plain)): State<HlsState>,
) -> Response {
    if name == "index.m3u8" {
        return (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "application/vnd.apple.mpegurl")],
            Body::from((*playlist).clone()),
        )
            .into_response();
    }
    if name == "plain.bin" {
        // 单流下载可能带 Range：按需切一刀，避免客户端认为长度不符
        let total = plain.len() as u64;
        if let Some(spec) = headers
            .get(header::RANGE)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("bytes="))
        {
            let mut parts = spec.split('-');
            let start = parts.next().and_then(|s| s.parse::<u64>().ok());
            let end = parts.next().and_then(|s| s.parse::<u64>().ok());
            if let Some(start) = start {
                let end = end.unwrap_or(total.saturating_sub(1)).min(total - 1);
                let body = plain[start as usize..=end as usize].to_vec();
                return (
                    StatusCode::PARTIAL_CONTENT,
                    [
                        (
                            header::CONTENT_RANGE,
                            format!("bytes {start}-{end}/{total}"),
                        ),
                        (header::CONTENT_LENGTH, body.len().to_string()),
                    ],
                    Body::from(body),
                )
                    .into_response();
            }
        }
        return (
            StatusCode::OK,
            [(header::CONTENT_LENGTH, total.to_string())],
            Body::from((*plain).clone()),
        )
            .into_response();
    }
    let i = name
        .trim_start_matches("seg")
        .trim_end_matches(".ts")
        .parse::<usize>()
        .unwrap_or(usize::MAX);
    let body = segs.get(i).cloned().unwrap_or_default();
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "video/mp2t")],
        Body::from(body),
    )
        .into_response()
}

fn make_bytes(len: usize, seed: u32) -> Vec<u8> {
    (0..len)
        .map(|i| ((i as u32 * 17 + seed) % 251) as u8)
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn hls_and_http_share_global_budget() {
    const SEG_LEN: usize = 128 * 1024;
    const SEG_COUNT: usize = 4;
    const PLAIN_LEN: usize = 256 * 1024;
    const LIMIT: u64 = 128 * 1024;

    let segs: Arc<Vec<Vec<u8>>> = Arc::new(
        (0..SEG_COUNT)
            .map(|i| make_bytes(SEG_LEN, i as u32 * 31))
            .collect(),
    );
    let plain: Arc<Vec<u8>> = Arc::new(make_bytes(PLAIN_LEN, 7));

    let mut playlist = String::from("#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:1\n");
    for i in 0..SEG_COUNT {
        playlist.push_str(&format!("#EXTINF:1.0,\nseg{i}.ts\n"));
    }
    playlist.push_str("#EXT-X-ENDLIST\n");

    let app = Router::new().route("/{file}", get(serve)).with_state((
        segs.clone(),
        Arc::new(playlist),
        plain.clone(),
    ));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let dir = std::env::temp_dir().join(format!(
        "felldl-hls-limit-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let data = dir.join("data");
    std::fs::create_dir_all(&data).unwrap();
    let engine = Engine::new(&data).unwrap();
    let mut settings = engine.settings();
    settings.global_speed_limit = LIMIT;
    settings.max_concurrent_tasks = 2;
    engine.update_settings(settings).unwrap();

    let started = std::time::Instant::now();
    let hls_id = engine
        .download_hls(
            &format!("http://127.0.0.1:{port}/index.m3u8"),
            Some(dir.to_string_lossy().to_string()),
            Some("limit.ts".into()),
        )
        .await
        .unwrap();
    let http_id = engine
        .add(AddTaskRequest {
            url: format!("http://127.0.0.1:{port}/plain.bin"),
            save_dir: Some(dir.to_string_lossy().to_string()),
            connections: Some(1),
            ..Default::default()
        })
        .await
        .unwrap();

    let mut done = (false, false);
    let deadline = std::time::Instant::now() + Duration::from_secs(45);
    while !(done.0 && done.1) {
        assert!(
            std::time::Instant::now() < deadline,
            "限速任务未在超时内结束: hls={:?} http={:?}",
            engine.get(&hls_id).map(|t| t.state),
            engine.get(&http_id).map(|t| t.state)
        );
        for (idx, id) in [hls_id.as_str(), http_id.as_str()].iter().enumerate() {
            let t = engine.get(id).unwrap();
            assert_ne!(t.state, TaskState::Error, "任务 {id} 失败: {:?}", t.error);
            if t.state == TaskState::Completed {
                if idx == 0 {
                    done.0 = true;
                } else {
                    done.1 = true;
                }
            }
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let elapsed = started.elapsed();

    let expected_hls: Vec<u8> = segs.iter().flat_map(|s| s.clone()).collect();
    assert_eq!(
        std::fs::read(dir.join("limit.ts")).unwrap(),
        expected_hls,
        "HLS 成品与源不一致"
    );
    let http_task = engine.get(&http_id).unwrap();
    assert_eq!(std::fs::read(&http_task.save_path).unwrap(), *plain);

    // 768 KiB / 128 KiB/s = 6s。留出调度抖动余量，低于 5s 说明 HLS 绕过了全局预算。
    let total = expected_hls.len() as u64 + plain.len() as u64;
    let expected_secs = total as f64 / LIMIT as f64;
    assert!(
        elapsed >= Duration::from_secs_f64(expected_secs * 0.8),
        "HLS 与 HTTP 总耗时 {elapsed:?} 明显短于共享预算应有的 ~{expected_secs:.1}s"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

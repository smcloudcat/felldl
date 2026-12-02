//! 日志链路端到端：引擎里的关键事件必须真的落到日志文件里。
//!
//! 单元测试只证明 logger 本身能写盘，这里验证「引擎 → log 宏 → 文件」这条线
//! 是通的，否则开发者面板打开后只会看到一片空白。

use axum::body::Body;
use axum::extract::State;
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Router;
use felldl_core::engine::Engine;
use felldl_core::model::{AddTaskRequest, TaskState};
use std::sync::Arc;

async fn handler(State(data): State<Arc<Vec<u8>>>) -> Response {
    (
        StatusCode::OK,
        [(header::CONTENT_LENGTH, data.len().to_string())],
        Body::from((*data).clone()),
    )
        .into_response()
}

#[tokio::test]
async fn engine_events_reach_log_file() {
    let data: Arc<Vec<u8>> = Arc::new((0..32 * 1024u32).map(|i| (i % 251) as u8).collect());
    let app = Router::new()
        .route("/log.bin", get(handler))
        .with_state(data.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let dir = std::env::temp_dir().join(format!("felldl-logengine-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    // 开发模式 + debug 级别：info 级的任务日志必须被记下来
    felldl_core::logging::init(&dir.join("logs"), true, "debug", 7).unwrap();

    let engine = Engine::new(&dir).unwrap();
    let mut s = engine.settings();
    s.dev_mode = true;
    s.log_level = "debug".into();
    s.dns_mode = "system".into();
    engine.update_settings(s).unwrap();

    let task_id = engine
        .add(AddTaskRequest {
            url: format!("http://127.0.0.1:{port}/log.bin"),
            save_dir: Some(dir.to_string_lossy().to_string()),
            connections: Some(2),
            ..Default::default()
        })
        .await
        .unwrap();

    let mut state = TaskState::Queued;
    for _ in 0..200 {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let t = engine.get(&task_id).unwrap();
        state = t.state;
        if state == TaskState::Completed || state == TaskState::Error {
            break;
        }
    }
    assert_eq!(state, TaskState::Completed);

    // 日志写入是同步的，但文件句柄每次追加都会重开，这里稍等一轮再读
    let mut text = String::new();
    for _ in 0..20 {
        text = felldl_core::logging::files()
            .iter()
            .map(|f| felldl_core::logging::read(&f.name, 256 * 1024).unwrap())
            .collect();
        if text.contains("完成") {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert!(
        text.contains("[task]"),
        "任务日志没有写进文件，实际内容:\n{text}"
    );
    assert!(text.contains("完成"), "缺少完成日志，实际内容:\n{text}");
    assert!(
        felldl_core::logging::tail(50)
            .iter()
            .any(|l| l.contains("[task]")),
        "内存缓冲里也没有任务日志"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

//! 本地 HTTP API 不得回传下载凭据。
//!
//! `/tasks` 直接序列化 Task，而 Task 里带 `cookie` 与 `password`（下载器自用的认证信息）。
//! 任何拿到 API token 的客户端——浏览器扩展面板、第三方脚本、被误贴进日志的响应——
//! 都会顺带拿到用户的账号。这里验证对外只给脱敏副本。

use felldl_core::engine::Engine;
use felldl_core::model::{now_ms, Task, TaskKind, TaskState};
use felldl_core::store::Store;
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

fn temp_root(tag: &str) -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!(
        "felldl-api-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .subsec_nanos()
    ));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn seed_task_with_secrets(root: &std::path::Path, save_dir: &str) -> String {
    let store = Store::new(root.to_path_buf()).unwrap();
    let task = Task {
        id: "api-redact-0001".into(),
        url: "https://example.com/private.bin".into(),
        kind: TaskKind::Http,
        mirrors: Vec::new(),
        file_name: "private.bin".into(),
        save_dir: save_dir.into(),
        save_path: std::path::Path::new(save_dir)
            .join("private.bin")
            .to_string_lossy()
            .to_string(),
        size: Some(1024),
        downloaded: 0,
        state: TaskState::Paused,
        error: None,
        error_code: None,
        retryable: None,
        rev: 0,
        connections: 8,
        segments: Vec::new(),
        supports_range: true,
        etag: Some("abc".into()),
        last_modified: None,
        content_type: None,
        referer: Some("https://example.com/page".into()),
        headers: std::collections::HashMap::new(),
        cookie: Some("SESSION=super-secret-cookie".into()),
        auth_origin: "https://example.com".into(),
        user_agent: None,
        speed_limit: 0,
        scheduled_at: None,
        created_at: now_ms(),
        completed_at: None,
        speed: 0,
        peers: 0,
        upload_speed: 0,
        bt_info_hash: None,
        category: None,
        username: Some("alice".into()),
        password: Some("super-secret-pass".into()),
        interval_secs: 0,
        resume_anchor: None,
        checkpoint_at: None,
    };
    store.save_task(&task).unwrap();
    task.id
}

async fn request_raw(
    port: u16,
    method: &str,
    path: &str,
    host: &str,
    extra_headers: &[(&str, &str)],
) -> String {
    let mut sock = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .expect("连接本地 API 失败");
    let extra = extra_headers
        .iter()
        .map(|(k, v)| format!("{k}: {v}\r\n"))
        .collect::<String>();
    let req =
        format!("{method} {path} HTTP/1.1\r\nHost: {host}\r\n{extra}Connection: close\r\n\r\n");
    sock.write_all(req.as_bytes()).await.unwrap();
    let mut resp = String::new();
    sock.read_to_string(&mut resp).await.unwrap();
    resp
}

async fn request(port: u16, path: &str, token: &str, extra_headers: &[(&str, &str)]) -> String {
    request_raw(
        port,
        "GET",
        &format!("{path}?token={token}"),
        &format!("127.0.0.1:{port}"),
        extra_headers,
    )
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn api_rejects_foreign_origins_and_hosts_but_allows_local_clients() {
    let root = temp_root("origin");
    let engine = Engine::new(&root).unwrap();
    let token = engine.settings().api_token.clone();
    let port = felldl_core::api::serve(engine.clone() as Arc<Engine>, 0)
        .await
        .expect("启动本地 API 失败");

    let local = request(port, "/stats", &token, &[]).await;
    assert!(
        local.starts_with("HTTP/1.1 200"),
        "无 Origin 客户端应可用: {local}"
    );

    let foreign = request(
        port,
        "/stats",
        &token,
        &[("Origin", "https://attacker.example")],
    )
    .await;
    assert!(
        foreign.starts_with("HTTP/1.1 403"),
        "外部网页来源应拒绝: {foreign}"
    );

    for origin in [
        "chrome-extension://",
        "chrome-extension://trusted@attacker.example",
        "moz-extension://extension/path",
        "chrome-extension://extension?token=secret",
        "null",
    ] {
        let response = request(port, "/stats", &token, &[("Origin", origin)]).await;
        assert!(
            response.starts_with("HTTP/1.1 403"),
            "非法 Origin {origin}: {response}"
        );
    }
    for host in [
        "localhost:80@attacker.example",
        "127.0.0.1:99999",
        "localhost:invalid",
    ] {
        let response = request_raw(port, "GET", "/ping", host, &[]).await;
        assert!(
            response.starts_with("HTTP/1.1 403"),
            "非法 Host {host}: {response}"
        );
    }

    let malicious_host = request_raw(port, "GET", "/ping", "attacker.example", &[]).await;
    assert!(
        malicious_host.starts_with("HTTP/1.1 403"),
        "非本地 Host 应拒绝: {malicious_host}"
    );

    let preflight = request_raw(
        port,
        "OPTIONS",
        "/add",
        &format!("127.0.0.1:{port}"),
        &[
            ("Origin", "chrome-extension://abcdefghijklmnop"),
            ("Access-Control-Request-Method", "POST"),
            (
                "Access-Control-Request-Headers",
                "content-type,x-felldl-token",
            ),
        ],
    )
    .await;
    assert!(
        preflight.starts_with("HTTP/1.1 200"),
        "扩展预检应成功: {preflight}"
    );
    assert!(
        preflight
            .to_ascii_lowercase()
            .contains("access-control-allow-origin: chrome-extension://abcdefghijklmnop"),
        "预检应只允许请求扩展来源: {preflight}"
    );

    let extension = request(
        port,
        "/stats",
        &token,
        &[("Origin", "chrome-extension://abcdefghijklmnop")],
    )
    .await;
    assert!(
        extension.starts_with("HTTP/1.1 200"),
        "扩展来源应可用: {extension}"
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn tasks_endpoint_never_returns_credentials() {
    let root = temp_root("redact");
    let out = root.join("dl");
    std::fs::create_dir_all(&out).unwrap();
    let id = seed_task_with_secrets(&root, &out.to_string_lossy());

    let engine = Engine::new(&root).unwrap();
    let token = engine.settings().api_token.clone();
    let port = felldl_core::api::serve(engine.clone() as Arc<Engine>, 0)
        .await
        .expect("启动本地 API 失败");

    let resp = request(port, "/tasks", &token, &[]).await;
    assert!(
        resp.contains(&id),
        "响应里应包含任务（否则这个用例没测到东西）: {resp}"
    );
    assert!(
        !resp.contains("super-secret-cookie"),
        "cookie 明文泄露到 API 响应: {resp}"
    );
    assert!(
        !resp.contains("super-secret-pass"),
        "password 明文泄露到 API 响应: {resp}"
    );
    // 凭据已经搬进加密凭据库（`Engine::new` 载入时迁移），任务 JSON 里不再有
    // cookie/password —— 所以 API 侧只剩「字段为空」，没有可掩码的内容。
    // 「有凭据 → ***」的掩码逻辑由 `model::Task::redacted` 的单元测试直接覆盖，
    // 这里继续保证的是「任何形式的明文都不能出现在响应里」。
    assert!(
        resp.contains("\"cookie\":null") && resp.contains("\"password\":null"),
        "凭据字段应为空而不是明文: {resp}"
    );
    // 凭据仍要能追溯到归属：auth_origin 与 username 照常返回
    assert!(
        resp.contains("https://example.com") && resp.contains("alice"),
        "凭据归属信息应保留: {resp}"
    );
    // 非敏感字段仍然照常返回，脱敏不能把接口搞坏
    assert!(resp.contains("private.bin"), "文件名应保留: {resp}");
    assert!(resp.contains("alice"), "用户名应保留: {resp}");

    let _ = std::fs::remove_dir_all(&root);
}

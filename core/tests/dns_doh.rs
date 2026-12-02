//! DoH 端到端测试：本地起一个最小 DoH 端点（HTTP/1.1 + `application/dns-message`），
//! 验证「自定义 DNS 填 https 形式地址」这条链路真的能解析出地址。
//!
//! 真实 DoH 一定走 TLS，这里用 `http://` 端点验证协议层（报文编解码、
//! POST 优先 / GET 回退、A→AAAA 顺序），TLS 由 reqwest 的 rustls 负责。

use std::net::SocketAddr;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

/// 造一个最小 DNS 应答：拷贝问题段，A 查询追加 127.0.0.1，AAAA 返回无记录
fn build_reply(query: &[u8]) -> Option<Vec<u8>> {
    if query.len() < 12 {
        return None;
    }
    let mut i = 12usize;
    loop {
        let len = *query.get(i)? as usize;
        if len == 0 {
            i += 1;
            break;
        }
        if len & 0xC0 != 0 {
            return None;
        }
        i += 1 + len;
    }
    let qend = i + 4;
    let question = query.get(12..qend)?;
    let qtype = u16::from_be_bytes([*query.get(i)?, *query.get(i + 1)?]);

    let mut out = Vec::with_capacity(qend + 16);
    out.extend_from_slice(&query[0..2]); // ID 原样返回
    out.extend_from_slice(&[0x81, 0x80]); // 标准应答 / 递归可用 / 无错误
    out.extend_from_slice(&[0x00, 0x01]); // QDCOUNT
    out.extend_from_slice(&[0x00, if qtype == 1 { 0x01 } else { 0x00 }]);
    out.extend_from_slice(&[0x00, 0x00]);
    out.extend_from_slice(&[0x00, 0x00]);
    out.extend_from_slice(question);
    if qtype == 1 {
        out.extend_from_slice(&[0xC0, 0x0C]);
        out.extend_from_slice(&[0x00, 0x01]); // A
        out.extend_from_slice(&[0x00, 0x01]); // IN
        out.extend_from_slice(&[0x00, 0x00, 0x00, 0x3C]); // TTL 60
        out.extend_from_slice(&[0x00, 0x04]);
        out.extend_from_slice(&[127, 0, 0, 1]);
    }
    Some(out)
}

fn b64url_decode(s: &str) -> Option<Vec<u8>> {
    const T: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = Vec::new();
    let mut acc: u32 = 0;
    let mut bits = 0u32;
    for b in s.bytes() {
        let v = T.iter().position(|c| *c == b)? as u32;
        acc = (acc << 6) | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    Some(out)
}

/// 读出完整 HTTP 请求，返回（方法, 路径, body）
async fn read_request(stream: &mut TcpStream) -> Option<(String, String, Vec<u8>)> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 2048];
    let head_end = loop {
        let n = stream.read(&mut chunk).await.ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break p + 4;
        }
        if buf.len() > 64 * 1024 {
            return None;
        }
    };

    let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
    let mut lines = head.lines();
    let first = lines.next()?;
    let mut it = first.split_whitespace();
    let method = it.next()?.to_string();
    let path = it.next()?.to_string();
    let mut content_len = 0usize;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            if k.eq_ignore_ascii_case("content-length") {
                content_len = v.trim().parse().unwrap_or(0);
            }
        }
    }

    let mut body = buf[head_end..].to_vec();
    while body.len() < content_len {
        let n = stream.read(&mut chunk).await.ok()?;
        if n == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..n]);
    }
    body.truncate(content_len);
    Some((method, path, body))
}

async fn respond(stream: &mut TcpStream, status: &str, body: &[u8]) {
    let head = format!(
        "HTTP/1.1 {status}\r\ncontent-type: application/dns-message\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(head.as_bytes()).await;
    let _ = stream.write_all(body).await;
    let _ = stream.flush().await;
}

/// 起一个本地 DoH 端点；`only_get = true` 时对 POST 回 405，用来验证 GET 回退
async fn spawn_doh(only_get: bool) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let _ = tokio::spawn(async move {
                let Some((method, path, body)) = read_request(&mut stream).await else {
                    return;
                };
                if only_get && method == "POST" {
                    respond(&mut stream, "405 Method Not Allowed", b"").await;
                    return;
                }
                let query = if method == "POST" {
                    body
                } else {
                    // GET /dns-query?dns=<base64url>
                    let Some(q) = path.split("dns=").nth(1) else {
                        respond(&mut stream, "400 Bad Request", b"").await;
                        return;
                    };
                    let Some(raw) = b64url_decode(q.split('&').next().unwrap_or(q)) else {
                        respond(&mut stream, "400 Bad Request", b"").await;
                        return;
                    };
                    raw
                };
                match build_reply(&query) {
                    Some(reply) => respond(&mut stream, "200 OK", &reply).await,
                    None => respond(&mut stream, "400 Bad Request", b"").await,
                }
            });
        }
    });
    addr
}

async fn assert_resolves(only_get: bool) {
    let addr = spawn_doh(only_get).await;
    let servers = felldl_core::dns::parse_servers(&format!("http://{addr}/dns-query")).unwrap();
    let ips = felldl_core::dns::resolve_with(&servers, "only-doh.test")
        .await
        .unwrap();
    assert!(
        ips.iter().any(|ip| ip.to_string() == "127.0.0.1"),
        "DoH 未返回预期地址: {ips:?}"
    );
}

#[tokio::test]
async fn doh_post_resolves() {
    assert_resolves(false).await;
}

#[tokio::test]
async fn doh_get_fallback_resolves() {
    assert_resolves(true).await;
}

/// 实测公共 DoH 端点：验证真实 HTTPS 端点（TLS + HTTP/2）可用。
/// 依赖外网，默认忽略，需要时手动跑 `cargo test --test dns_doh -- --ignored`。
#[tokio::test]
#[ignore = "需要外网访问公共 DoH 端点"]
async fn public_doh_live() {
    let servers = felldl_core::dns::parse_servers("https://doh.lwcat.cn/dns-query").unwrap();
    let ips = felldl_core::dns::resolve_with(&servers, "example.com")
        .await
        .unwrap();
    assert!(!ips.is_empty(), "公共 DoH 未返回地址");
    for ip in &ips {
        println!("example.com → {ip}");
    }
}

/// 引擎链路：设置里只填 DoH 端点时，真实下载请求必须走它解析出的地址
#[tokio::test]
async fn download_uses_doh() {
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

    let data: Arc<Vec<u8>> = Arc::new((0..64 * 1024u32).map(|i| (i % 251) as u8).collect());
    let app = Router::new()
        .route("/d.bin", get(handler))
        .with_state(data.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let http_port = listener.local_addr().unwrap().port();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let doh = spawn_doh(false).await;

    let dir = std::env::temp_dir().join(format!("felldl-doh-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let engine = Engine::new(&dir).unwrap();

    let mut s = engine.settings();
    s.dns_mode = "custom".into();
    s.dns_servers = format!("http://{doh}/dns-query");
    engine.update_settings(s).unwrap();

    // .felldltest 是虚构后缀，系统 DNS 必然解析失败：能下载成功就说明走了 DoH
    let task_id = engine
        .add(AddTaskRequest {
            url: format!("http://felldl-doh-probe.felldltest:{http_port}/d.bin"),
            save_dir: Some(dir.to_string_lossy().to_string()),
            connections: Some(2),
            ..Default::default()
        })
        .await
        .unwrap();

    let mut final_task = None;
    for _ in 0..200 {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        let t = engine.get(&task_id).unwrap();
        if t.state == TaskState::Completed || t.state == TaskState::Error {
            final_task = Some(t);
            break;
        }
    }
    let t = final_task.expect("任务在超时内未结束");
    assert_eq!(t.state, TaskState::Completed, "任务出错: {:?}", t.error);
    assert_eq!(std::fs::read(dir.join("d.bin")).unwrap(), *data);

    let _ = std::fs::remove_dir_all(&dir);
}

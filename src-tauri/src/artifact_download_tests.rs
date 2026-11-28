//! 更新包「换源下载」的端到端测试。
//!
//! 用一个手写的极简 HTTP 服务（支持 Range / 主动截断连接）复现两种真实故障：
//! 直连连不上、连上了但内容只吐一半。两条都必须能自动换到下一线路并续传。

use super::download_artifact_to_part;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};

/// 起一个只服务同一个文件的 HTTP 服务。
///
/// - `truncate_first`：第一条连接只写一半就断开（模拟线路被掐）
/// - `conns`：最多处理几个连接（测完由调用方 join）
fn spawn_server(
    body: Vec<u8>,
    truncate_first: bool,
    conns: usize,
) -> (u16, Arc<Mutex<Vec<String>>>, std::thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    let handle = std::thread::spawn(move || {
        for i in 0..conns {
            let Ok((mut sock, _)) = listener.accept() else {
                return;
            };
            let mut buf = [0u8; 4096];
            let mut head = String::new();
            loop {
                match sock.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        head.push_str(&String::from_utf8_lossy(&buf[..n]));
                        if head.contains("\r\n\r\n") {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
            log.lock().unwrap().push(head.clone());

            let start = head
                .lines()
                .find(|l| l.to_ascii_lowercase().starts_with("range:"))
                .and_then(|l| l.split("bytes=").nth(1))
                .and_then(|r| r.split('-').next())
                .and_then(|s| s.trim().parse::<usize>().ok())
                .unwrap_or(0)
                .min(body.len());

            let part = &body[start..];
            let mut resp = String::new();
            if start > 0 {
                resp.push_str(&format!(
                    "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {}-{}/{}\r\nConnection: close\r\n\r\n",
                    part.len(),
                    start,
                    body.len() - 1,
                    body.len()
                ));
            } else {
                resp.push_str(&format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    part.len()
                ));
            }
            let _ = sock.write_all(resp.as_bytes());
            if truncate_first && i == 0 {
                let _ = sock.write_all(&part[..part.len() / 2]);
                let _ = sock.flush();
                let _ = sock.shutdown(std::net::Shutdown::Both);
            } else {
                let _ = sock.write_all(part);
                let _ = sock.flush();
            }
        }
    });
    (port, seen, handle)
}

fn tmp_part(tag: &str) -> (std::path::PathBuf, std::path::PathBuf) {
    let dir = std::env::temp_dir().join(format!("felldl-part-{tag}-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    (dir.clone(), dir.join("update.bin.part"))
}

#[tokio::test]
async fn falls_back_to_next_line_when_direct_fails() {
    let body: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
    let (port, _seen, server) = spawn_server(body.clone(), false, 1);
    let (dir, part) = tmp_part("fallback");
    let client = reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(3))
        .build()
        .unwrap();

    let candidates = vec![
        // 127.0.0.1:1 上没人监听：模拟「直连不可用」
        "http://127.0.0.1:1/a.bin".to_string(),
        format!("http://127.0.0.1:{port}/a.bin"),
    ];
    download_artifact_to_part(&client, &candidates, &part, body.len() as u64, &|_, _| {})
        .await
        .expect("直连失败后应自动换到镜像并下载完成");

    assert_eq!(std::fs::read(&part).unwrap(), body, "内容必须与源一致");
    server.join().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn resumes_partial_download_on_another_line() {
    let body: Vec<u8> = (0..300_000u32).map(|i| (i % 97) as u8).collect();
    let (port, seen, server) = spawn_server(body.clone(), true, 2);
    let (dir, part) = tmp_part("resume");
    let client = reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(3))
        .build()
        .unwrap();

    let candidates = vec![
        format!("http://127.0.0.1:{port}/a.bin"),
        format!("http://127.0.0.1:{port}/b.bin"),
    ];
    download_artifact_to_part(&client, &candidates, &part, body.len() as u64, &|_, _| {})
        .await
        .expect("首条线路被截断后应换源续传");

    assert_eq!(
        std::fs::read(&part).unwrap(),
        body,
        "续传不能重头覆盖已下载的部分"
    );
    server.join().unwrap();
    let reqs = seen.lock().unwrap().clone();
    assert_eq!(reqs.len(), 2, "应该正好试了两条线路");
    assert!(
        reqs[1].to_ascii_lowercase().contains("range: bytes="),
        "第二条线路必须带 Range 续传：{}",
        reqs[1]
    );
    let _ = std::fs::remove_dir_all(&dir);
}

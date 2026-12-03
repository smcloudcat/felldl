//! FTP 传输正确性：二进制模式 + 传输完成应答 + 提前 EOF。
//!
//! 起一个最小的阻塞式 FTP 服务器（只实现本 crate 会用到的命令），
//! 用它验证三件此前被忽略的事：
//!   1. 下二进制文件必须显式 `TYPE I`，否则服务器按 ASCII 翻译换行，文件被改写；
//!   2. `RETR` 之后的完成应答（226/250）失败（426）不能被当成下载成功；
//!   3. 服务器提前关流时，长度与 SIZE 对不上必须报错，不能标成完成。

use felldl_core::{AddTaskRequest, Engine, TaskState};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// 含 0x00 / 0x0D / 0x0A 的内容：ASCII 模式一定会改写它
fn make_binary_payload(len: usize) -> Vec<u8> {
    let mut v = Vec::with_capacity(len);
    for i in 0..len {
        v.push(match i % 5 {
            0 => 0x00,
            1 => b'\r',
            2 => b'\n',
            3 => (i % 251) as u8,
            _ => 0xff,
        });
    }
    v
}

#[derive(Clone, Copy, PartialEq)]
enum Ending {
    /// 正常收尾：数据发完 + 226
    Complete,
    /// 数据发完但回 426（服务器认为传输失败）
    Abort426,
    /// 只发一半就关流，随后仍回 226
    ShortBody,
}

struct MockFtp {
    addr: SocketAddr,
    /// 服务端收到的原始命令行
    commands: Arc<Mutex<Vec<String>>>,
}

fn spawn_ftp(body: Vec<u8>, ending: Ending) -> MockFtp {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let commands = Arc::new(Mutex::new(Vec::new()));
    let cmds = commands.clone();
    let body = Arc::new(body);

    std::thread::spawn(move || {
        for conn in listener.incoming() {
            let Ok(conn) = conn else { break };
            let body = body.clone();
            let cmds = cmds.clone();
            std::thread::spawn(move || {
                let mut writer = conn.try_clone().unwrap();
                let mut reader = BufReader::new(conn);
                let _ = writer.write_all(b"220 mock ftp ready\r\n");
                let mut rest: usize = 0;
                // PASV 建立的数据监听器
                let mut data_listener: Option<TcpListener> = None;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        return;
                    }
                    let cmd = line.trim_end().to_string();
                    cmds.lock().unwrap().push(cmd.clone());
                    let upper = cmd.to_ascii_uppercase();
                    let (verb, arg) = match upper.split_once(' ') {
                        Some((v, a)) => (v.to_string(), a.to_string()),
                        None => (upper.clone(), String::new()),
                    };
                    let reply: String = match verb.as_str() {
                        "USER" => "331 need password\r\n".into(),
                        "PASS" => "230 login ok\r\n".into(),
                        "TYPE" => "200 type set\r\n".into(),
                        "SIZE" => format!("213 {}\r\n", body.len()),
                        "MDTM" => "213 20261202120000\r\n".into(),
                        "REST" => {
                            rest = arg.trim().parse::<usize>().unwrap_or(0);
                            "350 restart ok\r\n".into()
                        }
                        "PASV" => {
                            let dl = TcpListener::bind("127.0.0.1:0").unwrap();
                            let p = dl.local_addr().unwrap().port();
                            data_listener = Some(dl);
                            format!(
                                "227 Entering Passive Mode (127,0,0,1,{},{})\r\n",
                                p / 256,
                                p % 256
                            )
                        }
                        "RETR" => {
                            let _ = writer.write_all(b"150 opening data connection\r\n");
                            if let Some(dl) = data_listener.take() {
                                if let Ok((mut data, _)) = dl.accept() {
                                    let slice = &body[rest.min(body.len())..];
                                    match ending {
                                        Ending::ShortBody => {
                                            let half = slice.len() / 2;
                                            let _ = data.write_all(&slice[..half]);
                                        }
                                        _ => {
                                            let _ = data.write_all(slice);
                                        }
                                    }
                                    let _ = data.flush();
                                    drop(data);
                                }
                            }
                            match ending {
                                Ending::Abort426 => "426 transfer aborted\r\n".into(),
                                _ => "226 transfer complete\r\n".into(),
                            }
                        }
                        "QUIT" => {
                            let _ = writer.write_all(b"221 bye\r\n");
                            return;
                        }
                        _ => "200 ok\r\n".into(),
                    };
                    if writer.write_all(reply.as_bytes()).is_err() {
                        return;
                    }
                }
            });
        }
    });

    MockFtp { addr, commands }
}

fn temp_root(tag: &str) -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!(
        "felldl-ftp-{tag}-{}-{}",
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

fn new_engine(root: &std::path::Path) -> Arc<Engine> {
    Engine::new(root).unwrap()
}

async fn wait_done(engine: &Arc<Engine>, id: &str, timeout: Duration) -> felldl_core::Task {
    let start = std::time::Instant::now();
    loop {
        let t = engine.get(id).unwrap();
        if t.state == TaskState::Completed || t.state == TaskState::Error {
            return t;
        }
        assert!(
            start.elapsed() < timeout,
            "任务在 {timeout:?} 内没有结束，当前状态 {:?}",
            t.state
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn ftp_url(addr: SocketAddr, name: &str) -> String {
    format!("ftp://user:pass@{}/{}", addr, name)
}

/// 正常下载：必须显式切换二进制模式，且内容逐字节一致
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ftp_download_uses_binary_mode() {
    let payload = make_binary_payload(256 * 1024);
    let srv = spawn_ftp(payload.clone(), Ending::Complete);
    let root = temp_root("bin");
    let out = root.join("out");
    std::fs::create_dir_all(&out).unwrap();
    let engine = new_engine(&root);

    let id = engine
        .add(AddTaskRequest {
            url: ftp_url(srv.addr, "blob.bin"),
            save_dir: Some(out.to_string_lossy().to_string()),
            ..Default::default()
        })
        .await
        .unwrap();

    let t = wait_done(&engine, &id, Duration::from_secs(60)).await;
    assert_eq!(t.state, TaskState::Completed, "错误: {:?}", t.error);

    let cmds = srv.commands.lock().unwrap().clone();
    let typed_binary = cmds
        .iter()
        .any(|c| c.eq_ignore_ascii_case("TYPE I") || c.eq_ignore_ascii_case("TYPE L 8"));
    assert!(
        typed_binary,
        "下载前必须发 TYPE I（否则服务器按 ASCII 翻译换行），实际命令序列: {cmds:?}"
    );

    let got = std::fs::read(&t.save_path).unwrap();
    assert!(
        got == payload,
        "FTP 下载内容与源不一致（{} / {} 字节）",
        got.len(),
        payload.len()
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// Persisted offsets require both an exact local prefix and matching remote identity.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ftp_resume_rejects_missing_or_untrusted_parts() {
    let payload = make_binary_payload(256 * 1024);
    let srv = spawn_ftp(payload.clone(), Ending::Complete);
    let seed_root = temp_root("resume-seed");
    let seed_engine = new_engine(&seed_root);
    let id = seed_engine
        .add(AddTaskRequest {
            url: ftp_url(srv.addr, "resume.bin"),
            save_dir: Some(seed_root.to_string_lossy().to_string()),
            ..Default::default()
        })
        .await
        .unwrap();
    let template = wait_done(&seed_engine, &id, Duration::from_secs(10)).await;
    assert_eq!(template.state, TaskState::Completed);
    let seed_part = felldl_core::util::part_path(std::path::Path::new(&template.save_path));
    let seed_identity: serde_json::Value = serde_json::from_slice(
        &std::fs::read(format!("{}.remote-meta", seed_part.display())).unwrap(),
    )
    .unwrap();
    let original_modified = seed_identity["modified"].as_str().unwrap();
    drop(seed_engine);

    for (case, local_len, modified, expect_resume) in [
        ("matching", Some(65536usize), original_modified, true),
        ("missing", None, original_modified, false),
        ("short", Some(32768), original_modified, false),
        ("changed", Some(65536), "2026-12-01 12:00:00", false),
        ("oversize", Some(300000), original_modified, false),
    ] {
        let root = temp_root(case);
        let mut task = template.clone();
        task.state = TaskState::Paused;
        task.save_path = root.join("resume.bin").to_string_lossy().to_string();
        task.downloaded = if case == "oversize" { 300000 } else { 65536 };
        let part = felldl_core::util::part_path(std::path::Path::new(&task.save_path));
        if let Some(len) = local_len {
            let mut bytes = payload[..len.min(payload.len())].to_vec();
            bytes.resize(len, 0);
            std::fs::write(&part, bytes).unwrap();
        }
        let identity = serde_json::json!({
            "protocol": "ftp", "host": "127.0.0.1", "port": srv.addr.port(),
            "path": "/resume.bin", "size": payload.len(), "modified": modified
        });
        std::fs::write(
            format!("{}.remote-meta", part.display()),
            serde_json::to_vec(&identity).unwrap(),
        )
        .unwrap();
        {
            let store = felldl_core::store::Store::new(&root).unwrap();
            store.save_task(&task).unwrap();
        }
        srv.commands.lock().unwrap().clear();
        let engine = new_engine(&root);
        engine.resume(&task.id).await.unwrap();
        let result = wait_done(&engine, &task.id, Duration::from_secs(10)).await;
        assert_eq!(
            result.state,
            TaskState::Completed,
            "{case}: {:?}",
            result.error
        );
        assert_eq!(std::fs::read(&result.save_path).unwrap(), payload, "{case}");
        let commands = srv.commands.lock().unwrap().clone();
        assert_eq!(
            commands.iter().any(|line| line.starts_with("REST ")),
            expect_resume,
            "{case}: {commands:?}"
        );
        drop(engine);
        let _ = std::fs::remove_dir_all(root);
    }
    let _ = std::fs::remove_dir_all(seed_root);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ftp_tasks_share_global_budget_and_accept_live_limit_changes() {
    let payload = make_binary_payload(256 * 1024);
    let srv = spawn_ftp(payload.clone(), Ending::Complete);
    let root = temp_root("aggregate-limit");
    let engine = new_engine(&root);
    let mut settings = engine.settings();
    settings.global_speed_limit = 128 * 1024;
    settings.max_concurrent_tasks = 2;
    engine.update_settings(settings).unwrap();
    let started = std::time::Instant::now();
    let mut ids = Vec::new();
    for name in ["first.bin", "second.bin"] {
        ids.push(
            engine
                .add(AddTaskRequest {
                    url: ftp_url(srv.addr, name),
                    save_dir: Some(root.to_string_lossy().to_string()),
                    ..Default::default()
                })
                .await
                .unwrap(),
        );
    }
    for id in &ids {
        let task = wait_done(&engine, id, Duration::from_secs(15)).await;
        assert_eq!(task.state, TaskState::Completed, "{:?}", task.error);
        assert_eq!(std::fs::read(task.save_path).unwrap(), payload);
    }
    assert!(
        started.elapsed() >= Duration::from_secs(3),
        "two transfers bypassed shared budget"
    );

    let mut settings = engine.settings();
    settings.global_speed_limit = 1;
    engine.update_settings(settings).unwrap();
    let id = engine
        .add(AddTaskRequest {
            url: ftp_url(srv.addr, "live-change.bin"),
            save_dir: Some(root.to_string_lossy().to_string()),
            ..Default::default()
        })
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_ne!(engine.get(&id).unwrap().state, TaskState::Completed);
    let mut settings = engine.settings();
    settings.global_speed_limit = 0;
    engine.update_settings(settings).unwrap();
    let task = wait_done(&engine, &id, Duration::from_secs(5)).await;
    assert_eq!(task.state, TaskState::Completed, "{:?}", task.error);
    assert_eq!(std::fs::read(task.save_path).unwrap(), payload);
    let _ = std::fs::remove_dir_all(root);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ftp_pause_interrupts_pending_bandwidth_wait() {
    let srv = spawn_ftp(make_binary_payload(256 * 1024), Ending::Complete);
    let root = temp_root("pause-limit");
    let engine = new_engine(&root);
    let mut settings = engine.settings();
    settings.global_speed_limit = 1;
    engine.update_settings(settings).unwrap();
    let id = engine
        .add(AddTaskRequest {
            url: ftp_url(srv.addr, "paused.bin"),
            save_dir: Some(root.to_string_lossy().to_string()),
            ..Default::default()
        })
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if engine.get(&id).unwrap().downloaded > 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("FTP never reached bandwidth wait");
    tokio::time::timeout(Duration::from_secs(2), engine.pause(&id))
        .await
        .expect("pause remained blocked on bandwidth budget")
        .unwrap();
    let task = engine.get(&id).unwrap();
    assert_eq!(task.state, TaskState::Paused);
    // reserve_path creates an empty final-name placeholder before transfer.
    assert_eq!(std::fs::metadata(&task.save_path).unwrap().len(), 0);
    assert!(felldl_core::util::part_path(std::path::Path::new(&task.save_path)).exists());
    let _ = std::fs::remove_dir_all(root);
}

/// 服务器回 426：数据可能已经收全，但传输被判定失败，不能当成完成
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ftp_transfer_abort_is_error() {
    let payload = make_binary_payload(128 * 1024);
    let srv = spawn_ftp(payload, Ending::Abort426);
    let root = temp_root("abort");
    let out = root.join("out");
    std::fs::create_dir_all(&out).unwrap();
    let engine = new_engine(&root);

    let id = engine
        .add(AddTaskRequest {
            url: ftp_url(srv.addr, "abort.bin"),
            save_dir: Some(out.to_string_lossy().to_string()),
            ..Default::default()
        })
        .await
        .unwrap();

    let t = wait_done(&engine, &id, Duration::from_secs(60)).await;
    assert_eq!(
        t.state,
        TaskState::Error,
        "服务器回 426 却把任务标成完成（进度 {} / {:?}）",
        t.downloaded,
        t.size
    );
    let msg = t.error.clone().unwrap_or_default();
    assert!(
        msg.contains("传输") || msg.contains("426"),
        "错误信息应说明传输未正常结束，实际: {msg}"
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// 服务器提前关流（长度小于 SIZE）：必须报错，不能留下半个文件还标成完成
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ftp_short_body_is_error() {
    let payload = make_binary_payload(128 * 1024);
    let srv = spawn_ftp(payload.clone(), Ending::ShortBody);
    let root = temp_root("short");
    let out = root.join("out");
    std::fs::create_dir_all(&out).unwrap();
    let engine = new_engine(&root);

    let id = engine
        .add(AddTaskRequest {
            url: ftp_url(srv.addr, "short.bin"),
            save_dir: Some(out.to_string_lossy().to_string()),
            ..Default::default()
        })
        .await
        .unwrap();

    let t = wait_done(&engine, &id, Duration::from_secs(60)).await;
    assert_eq!(
        t.state,
        TaskState::Error,
        "只收到 {} / {:?} 字节却标成完成",
        t.downloaded,
        t.size
    );
    let msg = t.error.clone().unwrap_or_default();
    assert!(
        msg.contains("提前结束") || msg.contains("不完整") || msg.contains("长度不符"),
        "错误信息应说明长度不符，实际: {msg}"
    );

    let _ = std::fs::remove_dir_all(&root);
}

/// 极简 HTTP 服务器：不实现 Range，让引擎走单流分支
fn spawn_http(body: Vec<u8>) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let body = Arc::new(body);
    std::thread::spawn(move || {
        for conn in listener.incoming() {
            let Ok(mut conn) = conn else { break };
            let body = body.clone();
            std::thread::spawn(move || {
                let mut buf = [0u8; 4096];
                let mut req = Vec::new();
                loop {
                    match conn.read(&mut buf) {
                        Ok(0) | Err(_) => return,
                        Ok(n) => {
                            req.extend_from_slice(&buf[..n]);
                            if req.windows(4).any(|w| w == b"\r\n\r\n") {
                                break;
                            }
                        }
                    }
                }
                let head = String::from_utf8_lossy(&req).to_string();
                let is_head = head.starts_with("HEAD ");
                let mut resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nContent-Type: application/octet-stream\r\nConnection: close\r\n\r\n",
                    body.len()
                )
                .into_bytes();
                if !is_head {
                    resp.extend_from_slice(&body);
                }
                let _ = conn.write_all(&resp);
                let _ = conn.flush();
            });
        }
    });
    addr
}

/// HTTP 与 FTP 并发时共用同一份全局限速预算，而不是各跑各的
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn http_and_ftp_share_global_budget() {
    let payload = make_binary_payload(256 * 1024);
    let ftp = spawn_ftp(payload.clone(), Ending::Complete);
    let http_addr = spawn_http(payload.clone());
    let root = temp_root("mixed-limit");
    let engine = new_engine(&root);
    let mut settings = engine.settings();
    settings.global_speed_limit = 128 * 1024;
    settings.max_concurrent_tasks = 2;
    engine.update_settings(settings).unwrap();

    let started = std::time::Instant::now();
    let http_id = engine
        .add(AddTaskRequest {
            url: format!("http://{http_addr}/payload.bin"),
            save_dir: Some(root.to_string_lossy().to_string()),
            connections: Some(1),
            ..Default::default()
        })
        .await
        .unwrap();
    let ftp_id = engine
        .add(AddTaskRequest {
            url: ftp_url(ftp.addr, "payload-ftp.bin"),
            save_dir: Some(root.to_string_lossy().to_string()),
            ..Default::default()
        })
        .await
        .unwrap();

    for id in [&http_id, &ftp_id] {
        let t = wait_done(&engine, id, Duration::from_secs(30)).await;
        assert_eq!(t.state, TaskState::Completed, "{:?}", t.error);
        assert_eq!(
            std::fs::read(&t.save_path).unwrap(),
            payload,
            "协议 {} 的成品内容不一致",
            t.url
        );
    }
    let elapsed = started.elapsed();
    assert!(
        elapsed >= Duration::from_secs(3),
        "HTTP 与 FTP 未共享全局限速预算（512 KiB / 128 KiB/s 至少需要 4s，实际 {elapsed:?}）"
    );

    let _ = std::fs::remove_dir_all(&root);
}

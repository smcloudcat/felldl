//! SFTP 端到端：本地起一个最小 SSH/SFTP 服务，验证
//!   1. 密码认证 + TOFU 主机密钥后可完成下载，成品逐字节一致；
//!   2. 完成时写入远端身份 sidecar（size + mtime），供后续续传核对。
//!
//! 续传判定本身（身份变化/本地长度不符）由 `remote::tests` 的单元测试覆盖，
//! 这里不重复造暂停时序。

use felldl_core::{AddTaskRequest, Engine, TaskState};
use russh::keys::{Algorithm, PrivateKey};
use russh::server::{Auth, ChannelOpenHandle, Msg, Server as _, Session};
use russh::{Channel, ChannelId};
use russh_sftp::protocol::{
    Attrs, Data, FileAttributes, Handle, Name, OpenFlags, Status, StatusCode, Version,
};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

fn make_payload(len: usize) -> Vec<u8> {
    let mut v = Vec::with_capacity(len);
    let mut x: u32 = 0x9e37_79b9;
    for _ in 0..len {
        x = x.wrapping_mul(1664525).wrapping_add(1013904223);
        v.push((x >> 17) as u8);
    }
    v
}

#[derive(Clone, Default)]
struct TestSshServer {
    payload: Arc<Vec<u8>>,
    /// 客户端请求过的最大偏移，用来确认确实按 offset 读取
    max_offset: Arc<AtomicU64>,
}

impl russh::server::Server for TestSshServer {
    type Handler = TestSession;

    fn new_client(&mut self, _: Option<SocketAddr>) -> Self::Handler {
        TestSession {
            payload: self.payload.clone(),
            max_offset: self.max_offset.clone(),
            channels: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
        }
    }
}

struct TestSession {
    payload: Arc<Vec<u8>>,
    max_offset: Arc<AtomicU64>,
    channels: Arc<tokio::sync::Mutex<HashMap<ChannelId, Channel<Msg>>>>,
}

impl russh::server::Handler for TestSession {
    type Error = anyhow::Error;

    async fn auth_password(&mut self, _user: &str, _password: &str) -> Result<Auth, Self::Error> {
        Ok(Auth::Accept)
    }

    async fn channel_open_session(
        &mut self,
        channel: Channel<Msg>,
        reply: ChannelOpenHandle,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        self.channels.lock().await.insert(channel.id(), channel);
        reply.accept().await;
        Ok(())
    }

    async fn subsystem_request(
        &mut self,
        channel_id: ChannelId,
        name: &str,
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        if name != "sftp" {
            session.channel_failure(channel_id)?;
            return Ok(());
        }
        let channel = self.channels.lock().await.remove(&channel_id).unwrap();
        session.channel_success(channel_id)?;
        let handler = TestFs {
            payload: self.payload.clone(),
            max_offset: self.max_offset.clone(),
        };
        russh_sftp::server::run(channel.into_stream(), handler).await;
        Ok(())
    }
}

struct TestFs {
    payload: Arc<Vec<u8>>,
    max_offset: Arc<AtomicU64>,
}

impl russh_sftp::server::Handler for TestFs {
    type Error = StatusCode;

    fn unimplemented(&self) -> Self::Error {
        StatusCode::OpUnsupported
    }

    async fn init(
        &mut self,
        _version: u32,
        _extensions: HashMap<String, String>,
    ) -> Result<Version, Self::Error> {
        Ok(Version::new())
    }

    async fn realpath(
        &mut self,
        id: u32,
        path: russh_sftp::protocol::SftpString,
    ) -> Result<Name, Self::Error> {
        Ok(Name {
            id,
            files: vec![russh_sftp::protocol::File::dummy(path.as_str())],
        })
    }

    async fn stat(
        &mut self,
        id: u32,
        _path: russh_sftp::protocol::SftpString,
    ) -> Result<Attrs, Self::Error> {
        Ok(Attrs {
            id,
            attrs: file_attrs(self.payload.len() as u64),
        })
    }

    async fn lstat(
        &mut self,
        id: u32,
        _path: russh_sftp::protocol::SftpString,
    ) -> Result<Attrs, Self::Error> {
        Ok(Attrs {
            id,
            attrs: file_attrs(self.payload.len() as u64),
        })
    }

    async fn open(
        &mut self,
        id: u32,
        filename: russh_sftp::protocol::SftpString,
        _pflags: OpenFlags,
        _attrs: FileAttributes,
    ) -> Result<Handle, Self::Error> {
        Ok(Handle {
            id,
            handle: filename.into(),
        })
    }

    async fn read(
        &mut self,
        id: u32,
        _handle: russh_sftp::protocol::SftpHandle,
        offset: u64,
        len: u32,
    ) -> Result<Data, Self::Error> {
        self.max_offset.fetch_max(offset, Ordering::Relaxed);
        let start = offset as usize;
        if start >= self.payload.len() {
            return Err(StatusCode::Eof);
        }
        let end = (start + len as usize).min(self.payload.len());
        Ok(Data {
            id,
            data: self.payload[start..end].to_vec(),
        })
    }

    async fn close(
        &mut self,
        id: u32,
        _handle: russh_sftp::protocol::SftpHandle,
    ) -> Result<Status, Self::Error> {
        Ok(Status {
            id,
            status_code: StatusCode::Ok,
            error_message: "Ok".to_string(),
            language_tag: "en-US".to_string(),
        })
    }
}

fn file_attrs(size: u64) -> FileAttributes {
    let mut attrs = FileAttributes {
        size: Some(size),
        mtime: Some(1_766_000_000),
        ..Default::default()
    };
    attrs.set_regular(true);
    attrs
}

fn new_engine(root: &std::path::Path) -> Arc<Engine> {
    let data = root.join("data");
    std::fs::create_dir_all(&data).unwrap();
    Engine::new(&data).unwrap()
}

async fn wait_done(engine: &Engine, id: &str, timeout: Duration) -> felldl_core::Task {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        let task = engine.get(id).unwrap();
        if task.state.is_terminal() {
            return task;
        }
        if std::time::Instant::now() > deadline {
            panic!("任务 {id} 在 {timeout:?} 内没有结束，状态 {:?}", task.state);
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sftp_download_completes_and_records_remote_identity() {
    let payload = make_payload(192 * 1024);
    let max_offset = Arc::new(AtomicU64::new(0));
    let server = TestSshServer {
        payload: Arc::new(payload.clone()),
        max_offset: max_offset.clone(),
    };
    let config = Arc::new(russh::server::Config {
        auth_rejection_time: Duration::from_millis(10),
        auth_rejection_time_initial: Some(Duration::from_millis(0)),
        keys: vec![PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519).unwrap()],
        ..Default::default()
    });

    let (addr_tx, addr_rx) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        addr_tx.send(listener.local_addr().unwrap()).unwrap();
        let mut server = server;
        server.run_on_socket(config, &listener).await
    });
    let addr = addr_rx.await.unwrap();

    let root = std::env::temp_dir().join(format!(
        "felldl-sftp-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&root).unwrap();
    let engine = new_engine(&root);

    let id = engine
        .add(AddTaskRequest {
            url: format!("sftp://{addr}/data/payload.bin"),
            save_dir: Some(root.to_string_lossy().to_string()),
            username: Some("tester".into()),
            password: Some("secret".into()),
            connections: Some(1),
            ..Default::default()
        })
        .await
        .unwrap();

    let t = wait_done(&engine, &id, Duration::from_secs(60)).await;
    assert_eq!(t.state, TaskState::Completed, "{:?}", t.error);
    assert_eq!(
        std::fs::read(&t.save_path).unwrap(),
        payload,
        "SFTP 成品内容与源不一致"
    );
    assert_eq!(t.size, Some(payload.len() as u64));

    // 完成时 sidecar 应记录远端 size + mtime，供下次续传核对
    let sidecar = std::path::PathBuf::from(format!("{}.part.remote-meta", t.save_path));
    let raw = std::fs::read_to_string(&sidecar).expect("缺少 SFTP 远端身份 sidecar");
    assert!(
        raw.contains("\"protocol\":\"sftp\"") && raw.contains("\"size\":196608"),
        "sidecar 内容不符合预期: {raw}"
    );

    // 读取按 offset 分块推进，而不是一次性整文件读完
    assert!(
        max_offset.load(Ordering::Relaxed) > 0,
        "客户端没有按 offset 分块读取"
    );

    let _ = std::fs::remove_dir_all(&root);
}

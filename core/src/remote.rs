//! FTP / FTPS / SFTP 单流下载
//!
//! 结构：worker（blocking 线程或 tokio 任务）负责连接与读流，直接写文件、
//! 推进 `rt.downloaded` 与任务持久化；外层 `download` 只负责等待完成或取消
//! （取消时置位 flag，pause() 负责落 Paused 状态）。
//! 断点续传：FTP 用 REST（resume_transfer），SFTP 用 seek，起始偏移取
//! `rt.downloaded`（任务持久化中已保存）。

use crate::engine::{write_at, Engine, Runtime};
use crate::model::*;
use anyhow::{anyhow, bail, Context, Result};
use std::io::Read;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone)]
struct RemoteTarget {
    host: String,
    port: u16,
    path: String,
    username: String,
    password: String,
}

fn parse_remote_url(url: &str, default_port: u16) -> Result<RemoteTarget> {
    let lower = url.to_lowercase();
    let scheme_len = if lower.starts_with("sftp://") || lower.starts_with("ftps://") {
        7
    } else {
        6 // ftp://
    };
    let rest = &url[scheme_len..];
    let (authority, path) = match rest.find('/') {
        Some(p) => (&rest[..p], rest[p..].to_string()),
        None => bail!("URL 缺少文件路径"),
    };
    let authority = authority.split('@').next_back().unwrap_or(authority);
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) if !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()) => {
            (h.to_string(), p.parse().context("端口无效")?)
        }
        _ => (authority.to_string(), default_port),
    };
    if host.is_empty() {
        bail!("URL 缺少主机名");
    }
    Ok(RemoteTarget {
        host,
        port,
        path: if path.is_empty() { "/".into() } else { path },
        username: String::new(),
        password: String::new(),
    })
}

/// worker 完成状态
#[derive(Debug)]
pub(crate) enum Outcome {
    /// 正常完成
    Done,
    /// 被取消（暂停）
    Cancelled,
}

const CHUNK: usize = 64 * 1024;

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
struct RemoteIdentity {
    protocol: String,
    host: String,
    port: u16,
    path: String,
    size: u64,
    modified: String,
}

fn identity_path(part: &std::path::Path) -> std::path::PathBuf {
    let mut name = part.as_os_str().to_os_string();
    name.push(".remote-meta");
    name.into()
}

fn load_identity(part: &std::path::Path) -> Option<RemoteIdentity> {
    std::fs::read(identity_path(part))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<RemoteIdentity>(&bytes).ok())
}

fn resume_is_valid(
    start: u64,
    local_len: u64,
    stored_identity: Option<&RemoteIdentity>,
    remote_identity: Option<&RemoteIdentity>,
) -> bool {
    start > 0
        && local_len == start
        && remote_identity.is_some()
        && stored_identity == remote_identity
        && remote_identity.is_some_and(|identity| start <= identity.size)
}

fn save_identity(part: &std::path::Path, identity: &RemoteIdentity) -> Result<()> {
    let bytes = serde_json::to_vec(identity).context("序列化远端文件身份失败")?;
    std::fs::write(identity_path(part), bytes).context("保存远端文件身份失败")
}

fn remove_identity(part: &std::path::Path) {
    let _ = std::fs::remove_file(identity_path(part));
}

/// FTP 下载 worker（阻塞式，跑在 spawn_blocking）
#[allow(clippy::too_many_arguments)]
fn ftp_worker<S>(
    mut ftp: suppaftp::ImplFtpStream<S>,
    target: &RemoteTarget,
    start: u64,
    file: &std::fs::File,
    engine: &Arc<Engine>,
    rt: &Arc<Runtime>,
    cancel: &AtomicBool,
    cancel_token: CancellationToken,
    limiters: (Arc<crate::util::RateLimiter>, Arc<crate::util::RateLimiter>),
) -> Result<Outcome>
where
    S: suppaftp::TlsStream,
{
    // 必须显式 TYPE I：RFC 959 默认是 ASCII，服务器会把 LF 翻译成 CRLF，
    // 二进制文件（exe/zip/图片）会被悄悄改写，长度也对不上。
    ftp.transfer_type(suppaftp::types::FileType::Binary)
        .map_err(|e| anyhow!("切换到二进制传输模式失败: {e}"))?;

    // 文件大小
    let size = ftp.size(&target.path).ok().map(|s| s as u64);
    let modified = ftp.mdtm(&target.path).ok().map(|t| t.to_string());
    let identity = size.zip(modified).map(|(size, modified)| RemoteIdentity {
        protocol: "ftp".into(),
        host: target.host.clone(),
        port: target.port,
        path: target.path.clone(),
        size,
        modified,
    });
    let part = crate::util::part_path(std::path::Path::new(&rt.task.lock().save_path));
    let mut start = start;
    if start == 0 {
        file.set_len(0).context("清理 FTP part 失败")?;
        remove_identity(&part);
    } else {
        let stored_identity = load_identity(&part);
        let local_len = file.metadata()?.len();
        if !resume_is_valid(
            start,
            local_len,
            stored_identity.as_ref(),
            identity.as_ref(),
        ) {
            file.set_len(0).context("清理不可信的 FTP part 失败")?;
            remove_identity(&part);
            start = 0;
            rt.downloaded.store(0, Ordering::Relaxed);
            rt.task.lock().downloaded = 0;
            engine.persist_progress(rt);
        }
    }
    if let Some(identity) = identity.as_ref() {
        save_identity(&part, identity)?;
    }
    {
        let mut t = rt.task.lock();
        if let Some(sz) = size {
            t.size = Some(sz);
        }
    }

    if start > 0 {
        if let Some(sz) = size {
            if start > sz {
                bail!("FTP 续传起点超过远端文件大小：{start} > {sz}");
            }
            if start == sz {
                if file.metadata()?.len() != sz {
                    bail!("FTP 本地文件长度与远端大小不符");
                }
                return Ok(Outcome::Done);
            }
        }
        ftp.resume_transfer(start as usize)
            .map_err(|e| anyhow!("REST 续传失败: {e}"))?;
    }

    let mut stream = ftp
        .retr_as_stream(&target.path)
        .map_err(|e| anyhow!("RETR 失败: {e}"))?;

    let mut buf = vec![0u8; CHUNK];
    let mut offset = start;
    let runtime = tokio::runtime::Handle::current();
    let limiters = limiters.clone();
    let mut last_persist = std::time::Instant::now();
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Ok(Outcome::Cancelled);
        }
        let n = match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) => return Err(anyhow!("FTP 传输中断: {e}")),
        };
        write_at(file, &buf[..n], offset).context("写文件失败")?;
        offset += n as u64;
        rt.downloaded.store(offset, Ordering::Relaxed);

        // Admission is shared with HTTP/HLS and responds to pause immediately.
        let cancel_token = cancel_token.clone();
        if !runtime.block_on(limiters.0.acquire_cancellable(n as u64, &cancel_token))
            || !runtime.block_on(limiters.1.acquire_cancellable(n as u64, &cancel_token))
        {
            return Ok(Outcome::Cancelled);
        }

        // 每 2 秒持久化一次进度（进程被杀也能续传）——走合并队列避免阻塞。
        // 快照与入队在同一把锁内完成，避免覆盖 pause() 刚写入的暂停态。
        if last_persist.elapsed().as_secs() >= 2 {
            last_persist = std::time::Instant::now();
            engine.persist_progress(rt);
        }
    }
    // 完成应答必须检查：服务器回 426 时数据可能已收到一部分甚至全部，
    // 但传输是被判定失败的，不能当成下载成功（此前错误被 `let _ =` 丢掉了）。
    stream
        .finish()
        .map_err(|e| anyhow!("FTP 传输未正常结束（完成应答失败）: {e}"))?;
    // 已知长度时校验实收字节：服务器提前关流会走到这里
    if file.metadata()?.len() != offset {
        bail!(
            "FTP 本地 part 长度与已接收数据不符：{} / {offset}",
            file.metadata()?.len()
        );
    }
    if let Some(sz) = size {
        if offset != sz {
            bail!("FTP 传输长度不符：收到 {offset} / {sz} 字节");
        }
    }
    let _ = ftp.quit();
    Ok(Outcome::Done)
}

async fn sftp_worker(
    target: RemoteTarget,
    start: u64,
    file: &std::fs::File,
    engine: &Arc<Engine>,
    rt: &Arc<Runtime>,
    cancel: CancellationToken,
    limiters: (Arc<crate::util::RateLimiter>, Arc<crate::util::RateLimiter>),
) -> Result<Outcome> {
    use tokio::io::{AsyncReadExt, AsyncSeekExt};

    let config = Arc::new(russh::client::Config::default());
    // 主机密钥按 host+port 记忆在应用自己的 known_hosts 里：
    // 首次连接记录（TOFU），之后密钥变化直接拒绝，避免把口令发给冒充的服务器。
    let handler = SshHandler {
        host: target.host.clone(),
        port: target.port,
        known_hosts: engine.store.root.join("known_hosts"),
    };
    let mut session = russh::client::connect(config, (target.host.as_str(), target.port), handler)
        .await
        .map_err(|e| anyhow!("连接 SFTP 服务器失败: {e}"))?;
    let ok = session
        .authenticate_password(&target.username, &target.password)
        .await
        .map_err(|e| anyhow!("SFTP 认证失败: {e}"))?;
    if !ok.success() {
        bail!("SFTP 认证被拒绝（用户名或密码错误）");
    }
    let channel = session
        .channel_open_session()
        .await
        .map_err(|e| anyhow!("打开 SSH 通道失败: {e}"))?;
    channel
        .request_subsystem(true, "sftp")
        .await
        .map_err(|e| anyhow!("请求 sftp 子系统失败: {e}"))?;
    let sftp = russh_sftp::client::SftpSession::new(channel.into_stream())
        .await
        .map_err(|e| anyhow!("初始化 SFTP 会话失败: {e}"))?;
    sftp.set_timeout(30);

    let meta = sftp
        .metadata(&target.path)
        .await
        .map_err(|e| anyhow!("获取远端文件信息失败: {e}"))?;
    let size = meta.len();
    let modified = meta.mtime.map(|time| time.to_string());
    let identity = modified.map(|modified| RemoteIdentity {
        protocol: "sftp".into(),
        host: target.host.clone(),
        port: target.port,
        path: target.path.clone(),
        size,
        modified,
    });
    let part = crate::util::part_path(std::path::Path::new(&rt.task.lock().save_path));
    let mut start = start;
    if start == 0 {
        file.set_len(0).context("清理 SFTP part 失败")?;
        remove_identity(&part);
    } else {
        let stored_identity = load_identity(&part);
        let local_len = file.metadata()?.len();
        if !resume_is_valid(
            start,
            local_len,
            stored_identity.as_ref(),
            identity.as_ref(),
        ) {
            file.set_len(0).context("清理不可信的 SFTP part 失败")?;
            remove_identity(&part);
            start = 0;
            rt.downloaded.store(0, Ordering::Relaxed);
            rt.task.lock().downloaded = 0;
            engine.persist_progress(rt);
        }
    }
    if let Some(identity) = identity.as_ref() {
        save_identity(&part, identity)?;
    }
    {
        let mut t = rt.task.lock();
        t.size = Some(size);
    }

    if start > 0 && start > size {
        bail!("SFTP 续传起点超过远端文件大小：{start} > {size}");
    }
    if start > 0 && start == size {
        if file.metadata()?.len() != size {
            bail!("SFTP 本地文件长度与远端大小不符");
        }
        sftp.close().await.ok();
        return Ok(Outcome::Done);
    }

    let mut remote = sftp
        .open(&target.path)
        .await
        .map_err(|e| anyhow!("打开远端文件失败: {e}"))?;
    if start > 0 {
        remote
            .seek(std::io::SeekFrom::Start(start))
            .await
            .map_err(|e| anyhow!("SFTP seek 失败: {e}"))?;
    }

    let mut buf = vec![0u8; CHUNK];
    let mut offset = start;
    let mut last_persist = std::time::Instant::now();
    loop {
        if cancel.is_cancelled() {
            return Ok(Outcome::Cancelled);
        }
        let n = match remote.read(&mut buf).await {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) => return Err(anyhow!("SFTP 传输中断: {e}")),
        };
        write_at(file, &buf[..n], offset).context("写文件失败")?;
        offset += n as u64;
        rt.downloaded.store(offset, Ordering::Relaxed);

        if !limiters.0.acquire_cancellable(n as u64, &cancel).await
            || !limiters.1.acquire_cancellable(n as u64, &cancel).await
        {
            return Ok(Outcome::Cancelled);
        }

        if last_persist.elapsed().as_secs() >= 2 {
            last_persist = std::time::Instant::now();
            engine.persist_progress(rt);
        }
    }
    if file.metadata()?.len() != offset {
        bail!(
            "SFTP 本地 part 长度与已接收数据不符：{} / {offset}",
            file.metadata()?.len()
        );
    }
    if offset != size {
        sftp.close().await.ok();
        bail!("SFTP 传输长度不符：收到 {offset} / {size} 字节");
    }
    sftp.close().await.ok();
    Ok(Outcome::Done)
}

/// 主入口：在 run_task 的 FTP/SFTP 分支调用
pub(crate) async fn download(
    engine: Arc<Engine>,
    rt: Arc<Runtime>,
    generation: u64,
    cancel: &CancellationToken,
) -> Result<()> {
    let (kind, url, save_path, user, pass, speed_limit, start) = {
        let t = rt.task.lock();
        (
            t.kind,
            t.url.clone(),
            t.save_path.clone(),
            t.username.clone().unwrap_or_default(),
            t.password.clone().unwrap_or_default(),
            t.speed_limit,
            rt.downloaded.load(Ordering::Relaxed),
        )
    };
    let default_port = if kind == TaskKind::Sftp { 22 } else { 21 };
    let mut target = parse_remote_url(&url, default_port).map_err(|e| anyhow!("{e:#}"))?;
    if kind == TaskKind::Sftp {
        if user.is_empty() {
            bail!("SFTP 需要用户名（在新建任务里填写）");
        }
        target.username = user;
        target.password = pass;
    } else if !user.is_empty() {
        target.username = user;
        target.password = pass;
    }

    // 与 HTTP 一致：写入走 `<最终名>.part`，完成时由 finish_task 原子提交。
    // 未完成的任务不会在目录里留下一个「看起来已完成」的文件。
    let work_path = crate::util::part_path(std::path::Path::new(&save_path));
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .read(true)
        .open(&work_path)
        .with_context(|| format!("无法创建文件: {}", work_path.display()))?;
    // 进度记录只描述已确认写入的前缀。part 比进度短、或进度为零时，
    // 旧尾部都不能作为下载证据，必须清空并从头下载。
    let local_len = file.metadata().context("读取 part 文件信息失败")?.len();
    let mut start = start;
    if start == 0 {
        file.set_len(0).context("清理旧 part 失败")?;
        remove_identity(&work_path);
    } else if local_len != start {
        file.set_len(0).context("清理不可信的 part 文件失败")?;
        remove_identity(&work_path);
        start = 0;
        rt.downloaded.store(0, Ordering::Relaxed);
        {
            let mut t = rt.task.lock();
            t.downloaded = 0;
        }
        engine.persist_progress(&rt);
    }

    // 同时安装共享 limiter。global limiter 随设置即时更新，task limiter 随任务配置即时更新。
    let task_limiter = {
        let existing = rt.task_limiter.lock().clone();
        match existing {
            Some(limiter) => {
                limiter.set_limit(speed_limit);
                limiter
            }
            None => {
                let limiter = Arc::new(crate::util::RateLimiter::new(speed_limit));
                *rt.task_limiter.lock() = Some(limiter.clone());
                limiter
            }
        }
    };
    let global_limiter = engine.global_limiter.clone();
    let sftp_limiters = (global_limiter.clone(), task_limiter.clone());
    let ftp_limiters = (global_limiter, task_limiter);

    let outcome = if kind == TaskKind::Sftp {
        let cancel2 = cancel.clone();
        let engine2 = engine.clone();
        let rt2 = rt.clone();
        let joined = tokio::spawn(async move {
            sftp_worker(target, start, &file, &engine2, &rt2, cancel2, sftp_limiters).await
        })
        .await;
        match joined {
            Ok(inner) => inner.map_err(|e| anyhow!("SFTP 任务异常: {e:#}"))?,
            Err(e) => return Err(anyhow!("SFTP 任务异常: {e}")),
        }
    } else {
        let flag = Arc::new(AtomicBool::new(false));
        let flag2 = flag.clone();
        let rt2 = rt.clone();
        let engine2 = engine.clone();
        let cancel2 = cancel.clone();
        let secure = url.to_lowercase().starts_with("ftps://");
        let handle = tokio::task::spawn_blocking(move || {
            ftp_connect_and_run(
                target,
                secure,
                start,
                &file,
                &engine2,
                &rt2,
                &flag2,
                cancel2,
                ftp_limiters,
            )
        });
        // 桥接：blocking worker 无论何时退出，都兜底清理 running 与任务状态，
        // 避免暂停路径因 worker 卡在阻塞 IO 里而永久占用并发槽。
        let bridge_cancel = cancel.clone();
        let rt3 = rt.clone();
        let engine3 = engine.clone();
        let flag3 = flag.clone();
        let (tx, rx) = tokio::sync::oneshot::channel::<Result<Outcome>>();
        tokio::spawn(async move {
            let res = match handle.await {
                Ok(inner) => inner,
                Err(e) => Err(anyhow!("FTP 任务异常: {e}")),
            };
            // worker 已真正退出：清理运行标记；若是取消触发的退出，落 Paused。
            // 走统一入口：过期代号（已恢复/已删除）的收尾不会写盘也不会广播。
            if flag3.load(Ordering::Relaxed) || bridge_cancel.is_cancelled() {
                engine3.save_paused(&rt3, generation);
            } else if rt3.is_current(generation) {
                *rt3.running.lock() = false;
            }
            let _ = tx.send(res);
        });
        tokio::select! {
            res = rx => {
                let inner = res.map_err(|e| anyhow!("FTP 任务异常: {e}"))?;
                inner.map_err(|e| anyhow!("FTP 任务异常: {e:#}"))?
            }
            _ = cancel.cancelled() => {
                flag.store(true, Ordering::Relaxed);
                // bridge 任务会在 worker 退出后清理 running / 落 Paused
                return Ok(());
            }
        }
    };

    match outcome {
        Outcome::Done => {
            {
                let mut t = rt.task.lock();
                if t.size.is_none() {
                    t.size = Some(rt.downloaded.load(Ordering::Relaxed));
                }
            }
            engine.finish_task(&rt, generation)?;
            Ok(())
        }
        Outcome::Cancelled => {
            engine.save_paused(&rt, generation);
            Ok(())
        }
    }
}

/// FTPS 使用的 rustls 客户端配置。
///
/// **必须显式指定 provider**：依赖树里 `ring`（本 crate）与 `aws-lc-rs`
/// （其他依赖）可能同时被编译进来，此时 `ClientConfig::builder()` 找不到唯一
/// 默认 provider 会 panic，而 release 是 `panic=abort`，等同于应用直接退出。
/// 这里固定使用 ring 后端，与 `suppaftp` 的 `rustls-ring` 特性保持一致。
fn ftps_tls_config() -> Result<rustls::ClientConfig> {
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let cfg = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .context("初始化 FTPS TLS 协议版本失败")?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(cfg)
}

#[allow(clippy::too_many_arguments)]
fn ftp_connect_and_run(
    target: RemoteTarget,
    secure: bool,
    start: u64,
    file: &std::fs::File,
    engine: &Arc<Engine>,
    rt: &Arc<Runtime>,
    cancel: &AtomicBool,
    cancel_token: CancellationToken,
    limiters: (Arc<crate::util::RateLimiter>, Arc<crate::util::RateLimiter>),
) -> Result<Outcome> {
    let addr = format!("{}:{}", target.host, target.port);
    if secure {
        // FTPS：显式 TLS（rustls）
        let cfg = ftps_tls_config()?;
        let conn = suppaftp::RustlsConnector::from(Arc::new(cfg));
        let stream = suppaftp::RustlsFtpStream::connect(&addr)
            .map_err(|e| anyhow!("连接 FTPS 服务器失败: {e}"))?;
        let stream = stream
            .into_secure(conn, &target.host)
            .map_err(|e| anyhow!("FTPS TLS 升级失败: {e}"))?;
        ftp_login_and_run(
            stream,
            target,
            start,
            file,
            engine,
            rt,
            cancel,
            cancel_token,
            limiters,
        )
    } else {
        let stream =
            suppaftp::FtpStream::connect(&addr).map_err(|e| anyhow!("连接 FTP 服务器失败: {e}"))?;
        ftp_login_and_run(
            stream,
            target,
            start,
            file,
            engine,
            rt,
            cancel,
            cancel_token,
            limiters,
        )
    }
}

#[allow(clippy::too_many_arguments)]
fn ftp_login_and_run<S>(
    mut ftp: suppaftp::ImplFtpStream<S>,
    target: RemoteTarget,
    start: u64,
    file: &std::fs::File,
    engine: &Arc<Engine>,
    rt: &Arc<Runtime>,
    cancel: &AtomicBool,
    cancel_token: CancellationToken,
    limiters: (Arc<crate::util::RateLimiter>, Arc<crate::util::RateLimiter>),
) -> Result<Outcome>
where
    S: suppaftp::TlsStream,
{
    let user = if target.username.is_empty() {
        "anonymous".to_string()
    } else {
        target.username.clone()
    };
    let pass = if target.username.is_empty() {
        "felldl@example.com".to_string()
    } else {
        target.password.clone()
    };
    ftp.login(&user, &pass)
        .map_err(|e| anyhow!("FTP 登录失败: {e}"))?;
    ftp_worker(
        ftp,
        &target,
        start,
        file,
        engine,
        rt,
        cancel,
        cancel_token,
        limiters,
    )
}

#[derive(Debug)]
struct SshHandler {
    host: String,
    port: u16,
    known_hosts: std::path::PathBuf,
}

impl russh::client::Handler for SshHandler {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        server_public_key: &russh::keys::PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        use russh::keys::known_hosts::{check_known_hosts_path, learn_known_hosts_path};

        let key = server_public_key.public_key();
        match check_known_hosts_path(&self.host, self.port, &key, &self.known_hosts) {
            // 已记录且一致
            Ok(true) => Ok(true),
            // 首次见到该主机：记录后继续（TOFU，仅此一次）
            Ok(false) => {
                if let Err(e) =
                    learn_known_hosts_path(&self.host, self.port, &key, &self.known_hosts)
                {
                    log::warn!("[sftp] 无法保存主机密钥指纹（本次仍继续）: {e}");
                } else {
                    log::warn!(
                        "[sftp] 首次连接 {}:{}，已记录主机密钥 {}（如非预期请清理 known_hosts）",
                        self.host,
                        self.port,
                        key.fingerprint(russh::keys::HashAlg::Sha256)
                    );
                }
                Ok(true)
            }
            // 密钥变化：必须拒绝，不能把密码发给可能被冒充的服务器
            Err(e) => {
                log::warn!(
                    "[sftp] 主机密钥与已记录不一致，已拒绝连接 {}:{}（{}）。如确认服务器已换钥，请清理 {}",
                    self.host,
                    self.port,
                    e,
                    self.known_hosts.display()
                );
                Ok(false)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_resume_requires_matching_identity_and_exact_part_length() {
        let expected = RemoteIdentity {
            protocol: "ftp".into(),
            host: "example.test".into(),
            port: 21,
            path: "/file.bin".into(),
            size: 100,
            modified: "2024-01-01T00:00:00Z".into(),
        };
        let same = RemoteIdentity {
            protocol: "ftp".into(),
            host: "example.test".into(),
            port: 21,
            path: "/file.bin".into(),
            size: 100,
            modified: "2024-01-01T00:00:00Z".into(),
        };
        let changed = RemoteIdentity {
            modified: "2024-01-02T00:00:00Z".into(),
            ..same.clone()
        };

        assert!(resume_is_valid(40, 40, Some(&same), Some(&expected)));
        assert!(!resume_is_valid(40, 39, Some(&same), Some(&expected)));
        assert!(!resume_is_valid(40, 41, Some(&same), Some(&expected)));
        assert!(!resume_is_valid(40, 40, Some(&changed), Some(&expected)));
        assert!(!resume_is_valid(40, 40, Some(&same), None));
        assert!(!resume_is_valid(101, 101, Some(&same), Some(&expected)));
        assert!(!resume_is_valid(0, 0, Some(&same), Some(&expected)));
    }

    #[test]
    fn remote_identity_sidecar_round_trip_and_mismatch() {
        let part = std::env::temp_dir().join(format!(
            "felldl-remote-identity-{}.part",
            uuid::Uuid::new_v4()
        ));
        let identity = RemoteIdentity {
            protocol: "sftp".into(),
            host: "example.test".into(),
            port: 22,
            path: "/data.bin".into(),
            size: 512,
            modified: "1700000000".into(),
        };
        let changed = RemoteIdentity {
            size: 513,
            ..identity.clone()
        };

        save_identity(&part, &identity).expect("save identity");
        assert_eq!(load_identity(&part), Some(identity.clone()));
        assert!(resume_is_valid(
            128,
            128,
            load_identity(&part).as_ref(),
            Some(&identity)
        ));
        assert!(!resume_is_valid(
            128,
            128,
            load_identity(&part).as_ref(),
            Some(&changed)
        ));
        remove_identity(&part);
        assert!(load_identity(&part).is_none());
    }

    /// FTPS 作为“进程内第一个 TLS 操作”也必须能建出配置：
    /// 依赖树同时编译 ring 与 aws-lc-rs 时，`ClientConfig::builder()` 会 panic。
    #[test]
    fn ftps_tls_config_builds_without_default_provider() {
        let handle = std::thread::spawn(|| {
            let cfg = ftps_tls_config().expect("FTPS TLS 配置应可构建");
            // 再建一次，确认不依赖一次性全局安装
            let cfg2 = ftps_tls_config().expect("重复构建也应成功");
            (cfg.enable_sni, cfg2.enable_sni)
        });
        let (a, b) = handle.join().expect("构建 FTPS TLS 配置不得 panic");
        assert!(a && b);
    }
}

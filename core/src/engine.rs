//! 下载引擎：探测 → 分段 → 并发拉取 → 落盘 → 事件广播
//!
//! 关键设计：
//! * 文件**预先 set_len 分配**，各分片用独立文件句柄定位写入（pwrite），
//!   因此无需下载完成后合并，也没有额外的临时分片文件。
//! * 每个分片的 `done` 持久化在任务 JSON 里，进程重启后从 `start + done` 继续。
//! * 用 `If-Range` + ETag/Last-Modified 校验，服务器文件变了就整体重下，避免拼出坏文件。

use crate::error::FellError;
use crate::model::*;
use crate::store::Store;
use crate::util::{self, RateLimiter};
use anyhow::{anyhow, bail, Context, Result};
use futures_util::StreamExt;
use parking_lot::{Mutex, RwLock};
use reqwest::header::{
    ACCEPT_RANGES, CONTENT_DISPOSITION, CONTENT_LENGTH, CONTENT_RANGE, CONTENT_TYPE, COOKIE, ETAG,
    LAST_MODIFIED, RANGE, REFERER, USER_AGENT,
};
use reqwest::{Client, StatusCode};

fn validate_custom_headers(headers: &HashMap<String, String>) -> Result<HashMap<String, String>> {
    let forbidden = [
        "host",
        "content-length",
        "connection",
        "transfer-encoding",
        "upgrade",
        "proxy-authorization",
        "proxy-authenticate",
        "te",
        "trailer",
        "range",
        "accept-encoding",
    ];
    let mut out = HashMap::new();
    for (name, value) in headers {
        let name = reqwest::header::HeaderName::from_bytes(name.trim().as_bytes())
            .map_err(|_| anyhow!("无效的请求头名称: {name}"))?;
        if name.as_str().starts_with("if-")
            || forbidden
                .iter()
                .any(|n| name.as_str().eq_ignore_ascii_case(n))
        {
            bail!("不允许自定义引擎控制请求头: {}", name);
        }
        let value = reqwest::header::HeaderValue::from_str(value)
            .map_err(|_| anyhow!("请求头 {} 的值无效", name))?;
        if out
            .insert(name.as_str().to_string(), value.to_str()?.to_string())
            .is_some()
        {
            bail!("请求头名称重复: {}", name);
        }
    }
    Ok(out)
}

/// - 以 "Bearer " 开头，或形如 "Authorization: <value>" 的值 → 作为 Authorization 头发送
/// - 其余 → 作为 Cookie 头发送
fn apply_auth_cookie(req: reqwest::RequestBuilder, c: &str) -> reqwest::RequestBuilder {
    let t = c.trim();
    let lower = t.to_lowercase();
    if lower.starts_with("bearer ") || lower.starts_with("authorization:") {
        let v = if lower.starts_with("authorization:") {
            t.split_once(':')
                .map(|x| x.1.trim().to_string())
                .unwrap_or_default()
        } else {
            t.to_string()
        };
        if let Ok(hv) = reqwest::header::HeaderValue::from_str(&v) {
            return req.header(reqwest::header::AUTHORIZATION, hv);
        }
        return req;
    }
    req.header(COOKIE, t)
}

/// 一次请求可用的认证材料。核心约束：**只有目标地址与任务原始 origin 一致时**
/// 才会把 Cookie / 令牌 / Basic 施加到请求上。
///
/// 镜像站、CDN 回源、跨域跳转、http/https 互换、端口变化都属于不同 origin，
/// 默认永远收不到原站凭据；需要镜像认证时必须单独配置镜像自己的凭据。
#[derive(Clone, Copy)]
struct Creds<'a> {
    /// 原始用户地址的 origin（规范化后的 scheme://host:port）
    origin: &'a str,
    cookie: Option<&'a str>,
    basic: Option<(&'a str, &'a str)>,
    headers: &'a HashMap<String, String>,
}

impl<'a> Creds<'a> {
    fn new(
        origin: &'a str,
        cookie: Option<&'a str>,
        basic: Option<(&'a str, &'a str)>,
        headers: &'a HashMap<String, String>,
    ) -> Self {
        Self {
            origin,
            cookie,
            basic,
            headers,
        }
    }

    /// 从任务快照取凭据归属；旧任务没有 auth_origin 时回退到 url 的 origin。
    fn from_task(t: &'a Task) -> Self {
        let origin = if t.auth_origin.is_empty() {
            t.url.as_str()
        } else {
            t.auth_origin.as_str()
        };
        let basic = match (t.username.as_deref(), t.password.as_deref()) {
            (Some(u), p) if !u.is_empty() => Some((u, p.unwrap_or(""))),
            _ => None,
        };
        Self::new(origin, t.cookie.as_deref(), basic, &t.headers)
    }

    /// 目标地址是否允许携带本组凭据（解析失败一律拒绝）
    fn allows(&self, url: &str) -> bool {
        !self.origin.is_empty() && util::same_origin(self.origin, url)
    }

    /// 仅在与原始 origin 一致时附加认证头，否则原样返回（不附带任何凭据）
    fn apply(&self, req: reqwest::RequestBuilder, url: &str) -> reqwest::RequestBuilder {
        if !self.allows(url) {
            return req;
        }
        let mut req = req;
        if let Some(c) = self.cookie {
            req = apply_auth_cookie(req, c);
        }
        if let Some((u, p)) = self.basic {
            req = req.basic_auth(u, Some(p));
        }
        for (name, value) in self.headers {
            if let (Ok(name), Ok(value)) = (
                reqwest::header::HeaderName::from_bytes(name.as_bytes()),
                reqwest::header::HeaderValue::from_str(value),
            ) {
                req = req.header(name, value);
            }
        }
        req
    }
}
use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use tokio::sync::broadcast;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

/// 兜底 UA：被网站反盗链拒绝浏览器 UA 时使用
const FALLBACK_UA: &str = "felldl/0.1 (+https://github.com/felldl)";

/// 客户端池上限：不同 UA / Referer / 网卡 / 代理组合过多时按插入顺序淘汰。
/// reqwest::Client 内部是 Arc，clone 只是引用计数，共享同一个连接池。
const CLIENT_CACHE_CAP: usize = 8;

/// 分片读取的「空闲超时」：连续这么久没有收到任何新字节，就认定这条连接死了。
///
/// 为什么不能只靠 reqwest 的 `timeout`：那是**整个请求**的上限，400MB 在慢速源上本来就要
/// 跑几十分钟，只能设成小时级，于是「服务器静默挂掉」会表现为任务永远停在“下载中”。
/// 真机实测（A03 批次 C）：杀掉限速服务器后 2 分半钟仍无任何错误、进度一动不动，
/// 引擎根本没有机会进入自动重试。分片下载是持续数据流，60 秒零字节只可能是死连接。
const READ_IDLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

/// 等响应头的上限。
///
/// **这个洞比读超时更隐蔽**：连接池会复用空闲连接，服务器挂掉后那根“连接”在本地看起来
/// 还是好的，请求写进内核缓冲区就算成功，然后永远等不到响应头——此时既没有 body 可读，
/// 也就轮不到读超时/空闲看门狗。真机实测：杀掉限速服务器后任务停在“下载中”超过 5 分钟，
/// 引擎完全没有机会报错重试。30 秒足够慢速源把响应头吐完，也足够快地判定死连接。
const RESPONSE_HEADER_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// 平台报告断网时，引擎自己探测目标主机可达性的间隔
const SELF_PROBE_INTERVAL: std::time::Duration = std::time::Duration::from_secs(30);

/// 端口连得上就算「网络回来了」。
///
/// 只做 TCP 握手，不发 HTTP 请求：目的是判断「有没有路」，不是「这个 URL 能不能下」。
/// 服务器本身挂掉时这里会连不上，但那属于正常重试该处理的事，不是网络问题。
async fn tcp_reachable(host: &str, port: u16) -> bool {
    matches!(
        tokio::time::timeout(
            std::time::Duration::from_secs(3),
            tokio::net::TcpStream::connect((host, port))
        )
        .await,
        Ok(Ok(_))
    )
}

/// 发请求并限时等响应头；超时按「可重试的网络错误」处理
async fn send_with_header_timeout(
    req: reqwest::RequestBuilder,
    ctx: &'static str,
) -> Result<reqwest::Response, anyhow::Error> {
    match tokio::time::timeout(RESPONSE_HEADER_TIMEOUT, req.send()).await {
        Ok(r) => r.map_err(|e| anyhow::Error::new(e).context(ctx)),
        Err(_) => Err(crate::error::FellError::new(
            crate::error::ErrorKind::Timeout,
            format!(
                "{}：服务器 {} 秒没有返回响应头",
                ctx,
                RESPONSE_HEADER_TIMEOUT.as_secs()
            ),
        )
        .into()),
    }
}

const MAX_CREDENTIAL_REDIRECTS: usize = 10;

/// Send a request with redirects handled one hop at a time. Credential headers are
/// rebuilt for each destination and are only attached when it matches the original origin.
async fn send_with_credentials(
    client: &Client,
    method: reqwest::Method,
    initial_url: &str,
    headers: reqwest::header::HeaderMap,
    creds: Creds<'_>,
    ctx: &'static str,
) -> Result<reqwest::Response> {
    let mut url = reqwest::Url::parse(initial_url).context("请求地址无效")?;
    for redirects in 0..=MAX_CREDENTIAL_REDIRECTS {
        if !matches!(url.scheme(), "http" | "https") {
            bail!("重定向目标协议不受支持");
        }
        let mut hop_headers = headers.clone();
        if !util::same_origin(initial_url, url.as_str()) {
            hop_headers.remove(REFERER);
        }
        let mut request = client
            .request(method.clone(), url.clone())
            .headers(hop_headers);
        request = creds.apply(request, url.as_str());
        let response = send_with_header_timeout(request, ctx).await?;
        let status = response.status();
        if !matches!(
            status,
            StatusCode::MOVED_PERMANENTLY
                | StatusCode::FOUND
                | StatusCode::SEE_OTHER
                | StatusCode::TEMPORARY_REDIRECT
                | StatusCode::PERMANENT_REDIRECT
        ) {
            return Ok(response);
        }
        let Some(location) = response
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|v| v.to_str().ok())
        else {
            return Ok(response);
        };
        if redirects == MAX_CREDENTIAL_REDIRECTS {
            bail!("重定向次数超过限制");
        }
        let next = url.join(location).context("重定向地址无效")?;
        if !next.username().is_empty() || next.password().is_some() {
            bail!("重定向地址不能包含用户凭据");
        }
        url = next;
        // HEAD remains HEAD, and GET (including Range/If-Range) remains GET
        // for all supported redirect statuses.
        drop(response);
    }
    unreachable!("bounded redirect loop always returns or errors")
}

#[derive(Default)]
struct ClientCache {
    map: HashMap<String, Client>,
    order: std::collections::VecDeque<String>,
}

impl ClientCache {
    fn get(&self, key: &str) -> Option<Client> {
        self.map.get(key).cloned()
    }

    fn put(&mut self, key: String, client: Client) {
        while self.order.len() >= CLIENT_CACHE_CAP {
            if let Some(old) = self.order.pop_front() {
                self.map.remove(&old);
            } else {
                break;
            }
        }
        if self.map.insert(key.clone(), client).is_none() {
            self.order.push_back(key);
        }
    }
}

pub struct Engine {
    pub(crate) store: Store,
    settings: RwLock<Settings>,
    pub(crate) tasks: Mutex<HashMap<TaskId, Arc<Runtime>>>,
    /// 活跃任务索引：**非终态**任务的 id。
    ///
    /// 后台 tick（500ms）只遍历这里。历史任务（已完成 / 出错）可能上万条，
    /// 以前每轮都要遍历全表并逐个加任务锁，历史越多 CPU 越白烧；
    /// 现在 tick 的开销只与「活跃任务数」相关，与历史总量无关。
    live: Mutex<std::collections::HashSet<TaskId>>,
    /// 可重试失败的自动重试排期（见 `crate::retry`）。
    /// 与 `live` 分开：出错的任务不在活跃索引里，但仍然要能被「等会儿再试」。
    retries: Mutex<crate::retry::RetryBook>,
    /// 平台层报告的「当前有没有网络」。桌面端恒为 true；
    /// 安卓由 ConnectivityManager 每 2s 喂一次。断网时**不烧重试次数**，只挂着等。
    network_available: std::sync::atomic::AtomicBool,
    /// 上次「自己探一次网络」的时间（节流用）。
    ///
    /// 平台上报的在线状态是外部输入，可能因为一次查询异常 / 权限变更 / ROM 差异
    /// 长期停在「没有」。只信它，任务就会永久停在错误态、界面上却写着「稍后重试」。
    /// 所以断网且有任务在等重试时，引擎自己按 30s 节流去连一次目标主机端口，
    /// 通了就把标志翻回可用。只连端口、不动任务状态，界面上不会出现「闪一下下载中」。
    net_probe: Mutex<Option<std::time::Instant>>,
    /// 加密凭据库：cookie/password 不随任务 JSON 落盘（见 creds.rs）
    creds: crate::creds::CredStore,
    /// 定时任务的到期堆：`(到期毫秒, id)` 的**最小堆**（用 `Reverse` 包一层）。
    ///
    /// 为什么不用每轮扫活跃集合：1000 个定时任务就是每 500ms 拿 1000 次任务锁，
    /// 而真正到点的通常只有 0~1 个。堆让「没有任务到点」的代价降到一次 `peek`。
    /// 堆里允许有失效条目（用户改过时间、暂停、删除），取出时按真实状态校验后丢弃。
    sched_due: Mutex<std::collections::BinaryHeap<std::cmp::Reverse<(i64, TaskId)>>>,
    /// 任务产物归属：删除时只认登记过的路径，防止任务 JSON 被改动后误删别处
    paths: crate::paths::PathRegistry,
    /// 唤醒信号：没有活干时 tick 挂起等待，新增任务 / 恢复 / 网络变化时主动叫醒，
    /// 避免「闲着也每 500ms 醒一次」。
    wake: tokio::sync::Notify,
    /// BT 任务索引（含已完成但仍在做种的）：rqbit 状态轮询只遍历这里，
    /// 不再为了找出几个种子而锁住全表每一个任务。
    pub(crate) bt_ids: Mutex<std::collections::HashSet<TaskId>>,
    events: broadcast::Sender<EngineEvent>,
    /// 全局限速器
    pub(crate) global_limiter: Arc<RateLimiter>,
    /// HTTP 客户端池：按 (UA, Referer, 绑定网卡, 代理) 复用同一个 Client，
    /// 从而跨任务共享连接池与 TLS 会话，省掉每个任务重建连接池的内存与握手开销。
    clients: Mutex<ClientCache>,
    pub http_token: RwLock<String>,
    /// 整站抓取任务（可取消）
    pub(crate) grab_jobs: Mutex<HashMap<String, Arc<crate::grab::GrabJob>>>,
    /// BitTorrent 会话（首次添加磁力任务时惰性初始化）
    pub(crate) bt_session: tokio::sync::OnceCell<Arc<crate::bt::BtManager>>,
    /// 已经尝试过重新挂回会话的 BT 任务：rqbit 会话是内存态，
    /// 进程重启后需要按持久化记录重新 add，但失败不能每 500ms 重试一次
    pub(crate) bt_restore_tried: Mutex<std::collections::HashSet<TaskId>>,
}

pub(crate) struct Runtime {
    pub(crate) task: Mutex<Task>,
    /// 实时已下载字节（比 task.downloaded 更新更频繁）
    pub(crate) downloaded: AtomicU64,
    /// 每次启动下载都换新 token，因此暂停 → 恢复 → 再暂停都能正确中断
    pub(crate) cancel: Mutex<CancellationToken>,
    /// 本次会话内是否正在运行
    pub(crate) running: Mutex<bool>,
    /// 任务级限速器（运行中可由 set_task_speed_limit 动态调整）
    pub(crate) task_limiter: Mutex<Option<Arc<RateLimiter>>>,
    /// 运行代号（generation）：每次「开工」递增。
    ///
    /// worker 只允许用**自己那一代**写任务状态。这解决三类真实问题：
    /// 1) 暂停超时后用户点了恢复，旧 worker 收尾时把 `running` 清零，
    ///    导致并发槽被重复占用、同一文件被两个 worker 同时写；
    /// 2) 删除任务后 worker 迟到写回 Paused/Completed，任务在磁盘和 UI 上复活；
    /// 3) 旧 worker 的 Error 覆盖用户刚点的暂停。
    pub(crate) generation: AtomicU64,
    /// 任务版本号（每次内容变更 +1）。UI 靠它丢弃比当前更旧的快照，见 `Task::rev`。
    pub(crate) rev: AtomicU64,
    /// 正在被删除：从发起删除到记录消失之间，任何 worker 都不许再改状态/广播。
    /// 删除期间用户要的是「它消失」，不是「它先暂停了一下」。
    pub(crate) deleting: std::sync::atomic::AtomicBool,
    /// 本轮 worker 的句柄。
    ///
    /// 暂停/删除只有 `cancel` 信号 + 运行代号两道保险，它们保证**正确性**
    /// （迟到的写入会被丢弃），但管不住「文件句柄还开着」。Windows 上句柄没关
    /// 就删文件会失败，留下一个孤儿 `.part`；Unix 上也可能删完又被写回。
    /// 删除时主动 join 一次，才能确认 worker 真的退出了。
    pub(crate) worker: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl Runtime {
    /// 开始新的一代运行（resume / 取消 都调用）
    pub(crate) fn next_generation(&self) -> u64 {
        self.generation.fetch_add(1, Ordering::SeqCst) + 1
    }

    /// 当前代
    pub(crate) fn current_generation(&self) -> u64 {
        self.generation.load(Ordering::SeqCst)
    }

    /// 这一代是否仍然有效（没有恢复过、没有被取消/删除）
    pub(crate) fn is_current(&self, generation: u64) -> bool {
        self.current_generation() == generation
    }

    /// 推进任务版本号并返回新值。
    ///
    /// 必须在持有 `task` 锁时调用，并紧接着把它写回 `t.rev` 再取快照，
    /// 否则「版本号」和「内容」会不同步，UI 的乱序判断就失效了。
    pub(crate) fn bump_rev(&self) -> u64 {
        self.rev.fetch_add(1, Ordering::SeqCst) + 1
    }
}

/// 运行守卫：`run_task` 无论从哪条路径退出（完成 / 暂停 / 出错 / 解析失败），
/// 都保证 `running` 归零。否则并发槽被永久占用：任务再也 resume 不起来，
/// 队列里其他任务也被卡在「已满」。
///
/// 只清理**自己那一代**的 running：恢复后的新 worker 不能被旧 worker 的收尾误伤。
struct RunningGuard {
    rt: Arc<Runtime>,
    generation: u64,
}

impl Drop for RunningGuard {
    fn drop(&mut self) {
        if self.rt.is_current(self.generation) {
            *self.rt.running.lock() = false;
        }
    }
}

impl Runtime {
    pub(crate) fn new(task: Task) -> Arc<Self> {
        let task_rev = task.rev;
        Arc::new(Self {
            downloaded: AtomicU64::new(task.downloaded),
            cancel: Mutex::new(CancellationToken::new()),
            running: Mutex::new(false),
            task: Mutex::new(task),
            task_limiter: Mutex::new(None),
            generation: AtomicU64::new(0),
            // 从磁盘载入的任务可能带着上次的版本号，接着往上加，避免回绕
            rev: AtomicU64::new(task_rev),
            deleting: std::sync::atomic::AtomicBool::new(false),
            worker: Mutex::new(None),
        })
    }
}

// ───────────────────────── 平台相关的定位写入 ─────────────────────────

#[cfg(windows)]
pub(crate) fn write_at(file: &File, buf: &[u8], offset: u64) -> io::Result<()> {
    use std::os::windows::fs::FileExt;
    let mut written = 0usize;
    while written < buf.len() {
        let n = file.seek_write(&buf[written..], offset + written as u64)?;
        if n == 0 {
            return Err(io::Error::new(io::ErrorKind::WriteZero, "写入返回 0"));
        }
        written += n;
    }
    Ok(())
}

#[cfg(unix)]
pub(crate) fn write_at(file: &File, buf: &[u8], offset: u64) -> io::Result<()> {
    use std::os::unix::fs::FileExt;
    let mut written = 0usize;
    while written < buf.len() {
        let n = file.write_at(&buf[written..], offset + written as u64)?;
        if n == 0 {
            return Err(io::Error::new(io::ErrorKind::WriteZero, "写入返回 0"));
        }
        written += n;
    }
    Ok(())
}

// ───────────────────────── 探测结果 ─────────────────────────

#[derive(Debug, Default, Clone)]
struct ProbeInfo {
    size: Option<u64>,
    supports_range: bool,
    file_name: Option<String>,
    content_type: Option<String>,
    etag: Option<String>,
    last_modified: Option<String>,
    final_url: String,
    /// 探测成功时使用的 UA（下载阶段沿用，避免同一站点再次被拒）
    ua: Option<String>,
}

impl Engine {
    pub fn new(store_root: impl Into<std::path::PathBuf>) -> Result<Arc<Self>> {
        // 依赖树里 ring 与 aws-lc-rs 可能同时编译进来，rustls 无法自动选定唯一
        // 默认 provider 时会 panic（release = panic=abort，等于应用直接退出）。
        // 这里显式安装一次 ring 作为进程默认，重复调用只会返回 Err，可安全忽略。
        let _ = rustls::crypto::ring::default_provider().install_default();
        let root: std::path::PathBuf = store_root.into();
        let store = Store::new(root.clone()).context("初始化数据目录失败")?;
        let creds = crate::creds::CredStore::open(&root).context("初始化凭据库失败")?;
        let mut settings = store.load_settings();
        if settings.api_token.trim().is_empty() {
            settings.api_token = uuid::Uuid::new_v4().simple().to_string();
            let _ = store.save_settings(&settings);
        }
        let (tx, _) = broadcast::channel(512);
        let limiter = Arc::new(RateLimiter::new(settings.global_speed_limit));
        let token = settings.api_token.clone();

        let engine = Arc::new(Self {
            store,
            settings: RwLock::new(settings),
            tasks: Mutex::new(HashMap::new()),
            live: Mutex::new(std::collections::HashSet::new()),
            retries: Mutex::new(crate::retry::RetryBook::default()),
            network_available: std::sync::atomic::AtomicBool::new(true),
            net_probe: Mutex::new(None),
            creds,
            sched_due: Mutex::new(std::collections::BinaryHeap::new()),
            paths: crate::paths::PathRegistry::new(),
            wake: tokio::sync::Notify::new(),
            bt_ids: Mutex::new(std::collections::HashSet::new()),
            events: tx,
            global_limiter: limiter,
            clients: Mutex::new(ClientCache::default()),
            http_token: RwLock::new(token),
            grab_jobs: Mutex::new(HashMap::new()),
            bt_session: tokio::sync::OnceCell::new(),
            bt_restore_tried: Mutex::new(std::collections::HashSet::new()),
        });

        // 载入历史任务（进行中的已回落为 Paused）
        let loaded = engine.store.load_tasks();
        for mut t in loaded {
            // 旧版本的任务 JSON 里可能有明文凭据：迁入加密库，并立即重写该任务文件
            // （写入时会剥掉 cookie/password），保证明文不会继续躺在磁盘上。
            let migrated = t.cookie.is_some() || t.password.is_some() || !t.headers.is_empty();
            if migrated {
                let c = crate::creds::TaskCreds {
                    cookie: t.cookie.clone(),
                    password: t.password.clone(),
                    headers: t.headers.clone(),
                };
                if let Err(e) = engine.creds.set(&t.id, &c) {
                    log::warn!("[creds] 迁移任务 {} 的凭据失败：{e:#}", t.id);
                }
            } else if let Some(c) = engine.creds.get(&t.id) {
                t.cookie = c.cookie;
                t.password = c.password;
                t.headers = c.headers;
            }
            if migrated {
                let _ = engine.store.save_task(&t);
            }
            engine.index_task(Runtime::new(t));
        }
        // 后台循环负责：速度统计、进度广播、定时触发、并发泵
        engine.spawn_background();
        Ok(engine)
    }

    pub fn subscribe(&self) -> broadcast::Receiver<EngineEvent> {
        self.events.subscribe()
    }

    pub(crate) fn emit(&self, ev: EngineEvent) {
        let _ = self.events.send(ev);
    }

    pub fn settings(&self) -> Settings {
        self.settings.read().clone()
    }

    /// 更新设置：同步限速器、落盘、广播
    pub fn update_settings(&self, mut s: Settings) -> Result<()> {
        if s.api_token.trim().is_empty() {
            s.api_token = uuid::Uuid::new_v4().simple().to_string();
        }
        s.max_concurrent_tasks = s.max_concurrent_tasks.clamp(1, 16);
        s.default_connections = s.default_connections.clamp(1, 64);
        // 界面毛玻璃参数：收窄到合理区间，避免前端传入极端值把界面糊死
        s.ui_blur = s.ui_blur.min(40);
        s.ui_dim = s.ui_dim.min(90);
        s.ui_glass = s.ui_glass.clamp(40, 100);
        // 日志参数：保留天数收窄，级别立即生效（开发模式关闭时会自动降到 warn）
        s.log_keep_days = s.log_keep_days.clamp(1, 30);
        // 只有桌面壳层配了日志目录时才跟随设置调整级别；CLI / MCP 走 stderr，
        // 级别由 FELLDL_LOG 决定，不能被这里的设置覆盖掉。
        if crate::logging::dir().is_some() {
            crate::logging::configure(s.dev_mode, &s.log_level);
        }
        crate::logging::set_secret(&s.api_token);
        *self.http_token.write() = s.api_token.clone();
        self.global_limiter.set_limit(s.global_speed_limit);
        let _ = std::fs::create_dir_all(&s.download_dir);
        self.store.save_settings(&s).context("保存设置失败")?;
        *self.settings.write() = s.clone();
        self.emit(EngineEvent::SettingsUpdated(s));
        Ok(())
    }

    /// 修改单个任务的限速（0 = 跟随全局）
    pub fn set_task_speed_limit(&self, id: &str, limit: u64) -> Result<()> {
        let Some(rt) = self.tasks.lock().get(id).cloned() else {
            bail!("任务不存在");
        };
        let mut t = rt.task.lock();
        t.speed_limit = limit;
        let snap = t.clone();
        drop(t);
        // 运行中的任务立即应用新限速（此前只在启动时读取一次）
        if let Some(l) = rt.task_limiter.lock().as_ref() {
            l.set_limit(limit);
        }
        self.store.save_task(&snap)?;
        self.emit(EngineEvent::TaskUpdated(snap));
        Ok(())
    }

    /// 调整任务连接数（仅对未开始或已暂停的任务生效）
    pub fn set_task_connections(&self, id: &str, conns: usize) -> Result<()> {
        let Some(rt) = self.tasks.lock().get(id).cloned() else {
            bail!("任务不存在");
        };
        let mut t = rt.task.lock();
        if t.state.is_active() {
            bail!("任务运行中，请先暂停再调整连接数");
        }
        t.connections = conns.clamp(1, 64);
        // 重置分片，下次按新连接数重新规划（已下字节仍在文件里，会从头重下）
        t.segments.clear();
        let snap = t.clone();
        drop(t);
        self.store.save_task(&snap)?;
        self.emit(EngineEvent::TaskUpdated(snap));
        Ok(())
    }

    pub fn snapshot(&self) -> Vec<Task> {
        let map = self.tasks.lock();
        let mut v: Vec<Task> = map
            .values()
            .map(|r| {
                let mut t = r.task.lock().clone();
                t.downloaded = r.downloaded.load(Ordering::Relaxed);
                t
            })
            .collect();
        v.sort_by_key(|t| std::cmp::Reverse(t.created_at));
        v
    }

    /// 判断任务是否属于某个筛选视图。
    ///
    /// 语义必须与 UI 的筛选按钮一致（下载中含排队与探测、暂停含定时），
    /// 否则分页之后「下载中」会漏掉排队任务——而它们确实会被调度起来。
    fn matches_filter(t: &Task, filter: &str, category: Option<&str>) -> bool {
        if let Some(c) = category {
            if t.category.as_deref() != Some(c) {
                return false;
            }
        }
        match filter {
            "downloading" => matches!(
                t.state,
                TaskState::Downloading | TaskState::Probing | TaskState::Queued
            ),
            "completed" => t.state == TaskState::Completed,
            "paused" => matches!(t.state, TaskState::Paused | TaskState::Scheduled),
            "error" => t.state == TaskState::Error,
            _ => true,
        }
    }

    /// 按当前筛选取一页任务（created_at 倒序，同毫秒按 id 倒序保证稳定）。
    ///
    /// 只克隆这一页的 Task，不克隆整张表：10000 条历史时整表 snapshot 的克隆+序列化
    /// 才是启动的大头（见 `core/examples/bench_hotpath.rs`）。
    pub fn page(
        &self,
        filter: &str,
        category: Option<&str>,
        offset: usize,
        limit: usize,
    ) -> TaskPage {
        let limit = limit.clamp(1, 500);
        let map = self.tasks.lock();
        // 先只收「键 + 引用」，排序后再从命中的那几条取完整快照
        let mut matched: Vec<(i64, TaskId, Arc<Runtime>)> = Vec::new();
        for rt in map.values() {
            let t = rt.task.lock();
            if Self::matches_filter(&t, filter, category) {
                matched.push((t.created_at, t.id.clone(), rt.clone()));
            }
        }
        matched.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
        let total = matched.len();
        let items = matched
            .iter()
            .skip(offset)
            .take(limit)
            .map(|(_, _, rt)| {
                let mut t = rt.task.lock().clone();
                t.downloaded = rt.downloaded.load(Ordering::Relaxed);
                t
            })
            .collect();
        TaskPage {
            items,
            total,
            has_more: offset.saturating_add(limit) < total,
        }
    }

    /// 侧边栏计数与总速度：分页后 UI 手里只有当前页，这些数不能靠本地数组算。
    pub fn stats(&self) -> TaskStats {
        let map = self.tasks.lock();
        let mut st = TaskStats::default();
        for rt in map.values() {
            let t = rt.task.lock();
            st.counts.all += 1;
            match t.state {
                TaskState::Downloading | TaskState::Probing => {
                    st.counts.downloading += 1;
                    st.active += 1;
                    st.total_speed += t.speed;
                }
                TaskState::Queued => st.counts.downloading += 1,
                TaskState::Completed => st.counts.completed += 1,
                TaskState::Paused => st.counts.paused += 1,
                TaskState::Error => st.counts.error += 1,
                TaskState::Scheduled => {}
            }
        }
        st
    }

    /// 平台层上报网络是否可用。
    ///
    /// 安卓侧每 2s 从 ConnectivityManager 读一次（桌面端不需要，默认恒为 true）。
    /// 用途只有一个：**断网期间不要烧掉自动重试次数**，而是把排期挂着；
    /// 恢复的那一刻把所有等待中的任务提前到现在，用户不用等退避走完。
    pub fn set_network_available(&self, up: bool) {
        let was = self.network_available.swap(up, Ordering::SeqCst);
        if up && !was {
            let now = std::time::Instant::now();
            // 一次加锁拿到列表再改：同一把 std::Mutex 不能嵌套 lock（不可重入）
            let mut book = self.retries.lock();
            let waiting = book.waiting();
            for id in waiting {
                book.hurry(&id, now);
            }
            drop(book);
            // 排期被提前到现在了，叫醒 tick 立刻处理（否则要等下一轮空闲间隔）
            self.wake.notify_one();
        }
    }

    pub fn network_available(&self) -> bool {
        self.network_available.load(Ordering::SeqCst)
    }

    /// 到了「该自己探一次网络」的时候吗（30s 节流，顺带把时间戳推后）
    fn should_self_probe(&self) -> bool {
        let mut last = self.net_probe.lock();
        match *last {
            Some(t) if t.elapsed() < SELF_PROBE_INTERVAL => false,
            _ => {
                *last = Some(std::time::Instant::now());
                true
            }
        }
    }

    /// 任务的目标主机端口（用于「平台说没网时自己探一次」）
    fn task_endpoint(&self, id: &str) -> Option<(String, u16)> {
        let rt = self.tasks.lock().get(id).cloned()?;
        let url = rt.task.lock().url.clone();
        let u = reqwest::Url::parse(&url).ok()?;
        let host = u.host_str()?.to_string();
        let port = u.port_or_known_default()?;
        Some((host, port))
    }

    /// 有没有任务在等自动重试（给平台层/UI 用）
    pub fn retry_waiting(&self) -> usize {
        self.retries.lock().len()
    }

    /// 真正在传输的任务 id（`Probing` / `Downloading`）。
    ///
    /// 给平台层判断「要不要挂前台服务 / 保持唤醒」用：这类判断每几秒问一次，
    /// 走 `snapshot()` 得克隆全部任务再筛，历史任务一多就白付 O(历史) 代价；
    /// 这里只遍历活跃索引，代价与活跃数相关。
    ///
    /// **不能用 `live` 的全体代替**：暂停、排队、定时任务都留在活跃索引里
    /// （tick 靠它们补发快照），拿全量判断会让「任务早停了、通知还挂着」，
    /// 反而变成用户眼里的假进度。
    pub fn transferring_ids(&self) -> Vec<TaskId> {
        // 先把 id 拷出来再逐个查表：避免持有 live 锁的同时去锁 tasks
        // （unindex_task 的加锁顺序是 tasks → live，混着用会埋死锁）
        let ids: Vec<TaskId> = {
            let live = self.live.lock();
            live.iter().cloned().collect()
        };
        let mut out = Vec::new();
        for id in ids {
            let rt = {
                let map = self.tasks.lock();
                map.get(&id).cloned()
            };
            if let Some(rt) = rt {
                if rt.task.lock().state.is_active() {
                    out.push(id);
                }
            }
        }
        out
    }

    /// 真正在传输的任务数
    pub fn transferring_count(&self) -> usize {
        self.transferring_ids().len()
    }

    /// 暂停所有「正在传或即将传」的任务，返回真正被暂停的条数。
    ///
    /// 通知栏上的「暂停」按钮走这里。刻意**不动** `Scheduled`：那是用户设的定时，
    /// 暂停会把它变成普通 `Paused`，等于悄悄丢掉定时信息。
    /// 也刻意包含 `Queued`：只暂停正在跑的那一条，空出的并发槽会立刻把排队任务拉起来，
    /// 用户看到的就是「按了暂停，通知又冒出来」。
    pub async fn pause_all_live(&self) -> usize {
        let targets: Vec<String> = {
            let map = self.tasks.lock();
            map.iter()
                .filter_map(|(id, rt)| {
                    let st = rt.task.lock().state;
                    let hit = st.is_active() || st == TaskState::Queued;
                    hit.then(|| id.clone())
                })
                .collect()
        };
        let mut n = 0;
        for id in targets {
            if self.pause(&id).await.is_ok() {
                n += 1;
            }
        }
        n
    }

    pub fn get(&self, id: &str) -> Option<Task> {
        let map = self.tasks.lock();
        map.get(id).map(|r| {
            let mut t = r.task.lock().clone();
            t.downloaded = r.downloaded.load(Ordering::Relaxed);
            t
        })
    }

    pub(crate) fn client(&self, task: Option<&Task>) -> Result<Client> {
        let ua = self.settings.read().user_agent.clone();
        self.client_with_ua(task, &ua)
    }

    pub(crate) fn client_with_ua(&self, task: Option<&Task>, ua: &str) -> Result<Client> {
        self.client_with_ua_redirect(task, ua, true)
    }

    fn client_without_redirects(&self, task: Option<&Task>, ua: &str) -> Result<Client> {
        self.client_with_ua_redirect(task, ua, false)
    }

    fn client_with_ua_redirect(
        &self,
        task: Option<&Task>,
        ua: &str,
        follow_redirects: bool,
    ) -> Result<Client> {
        let s = self.settings.read().clone();
        let referer = task.and_then(|t| t.referer.clone()).unwrap_or_default();
        let dns_active = s.dns_mode.trim() == "custom" && !s.dns_servers.trim().is_empty();
        // 池化键：影响底层连接池配置的全部因素（Referer 通过默认头实现，也一并计入）
        let key = format!(
            "{ua}\u{1}{referer}\u{1}{}\u{1}{}\u{1}{}\u{1}{}\u{1}{}\u{1}{follow_redirects}",
            s.bind_ip.trim(),
            s.proxy.to_url().unwrap_or_default(),
            if dns_active { s.dns_servers.trim() } else { "" },
            s.max_concurrent_tasks,
            s.default_connections
        );
        if let Some(c) = self.clients.lock().get(&key) {
            return Ok(c);
        }
        // 空闲连接上限按「同时在跑的任务数 × 每任务连接数」估算：
        // 多任务共享同一个连接池时够用，又不会为单任务预留过多连接（省内存与端口）
        let idle_cap = (s.max_concurrent_tasks.clamp(1, 32) * s.default_connections.clamp(1, 32))
            .clamp(8, 256);
        let mut b = Client::builder()
            .user_agent(ua)
            .connect_timeout(std::time::Duration::from_secs(20))
            // 总超时只是兜底：大文件本来就要跑几小时，它拦不住「连接还活着但永远不吐字节」。
            // 那种死连接由读取处的空闲看门狗负责（见 READ_IDLE_TIMEOUT）。
            .timeout(std::time::Duration::from_secs(3600))
            .pool_max_idle_per_host(idle_cap);
        if follow_redirects {
            b = b.redirect(reqwest::redirect::Policy::limited(10));
        } else {
            b = b.redirect(reqwest::redirect::Policy::none());
        }
        // 自定义 DNS：解析交给 hickory（支持 UDP / TCP / DoH），
        // 初始化失败则回退系统解析（不阻断下载）
        if dns_active {
            b = crate::dns::attach(b, &s);
        }
        // 绑定指定网络接口（IPv4 / IPv6 均可）
        if !s.bind_ip.trim().is_empty() {
            if let Ok(ip) = s.bind_ip.trim().parse::<std::net::IpAddr>() {
                b = b.local_address(ip);
            }
        }
        if let Some(url) = s.proxy.to_url() {
            let p = reqwest::Proxy::all(&url).with_context(|| format!("代理地址无效: {url}"))?;
            b = b.proxy(p);
        }
        if !referer.is_empty() {
            if let Ok(v) = reqwest::header::HeaderValue::from_str(&referer) {
                let mut hm = reqwest::header::HeaderMap::new();
                hm.insert(REFERER, v);
                b = b.default_headers(hm);
            }
        }
        let client = b.build()?;
        self.clients.lock().put(key, client.clone());
        Ok(client)
    }

    // ───────────────────────── 添加任务 ─────────────────────────

    /// 添加任务并返回任务 ID。会先做一次探测以获取大小与是否支持分段。
    pub async fn add(self: &Arc<Self>, req: AddTaskRequest) -> Result<TaskId> {
        let url = req.url.trim().to_string();
        // 磁力 / .torrent 交给 BT 管理器处理
        if url.starts_with("magnet:") {
            return self.bt_add(&url, &req).await;
        }
        // FTP / SFTP：单流下载，无需 HTTP 探测
        let lower = url.to_lowercase();
        if lower.starts_with("ftp://")
            || lower.starts_with("ftps://")
            || lower.starts_with("sftp://")
        {
            return self.add_remote(req, url).await;
        }
        if !(url.starts_with("http://") || url.starts_with("https://")) {
            bail!("仅支持 http/https/ftp/sftp 链接");
        }
        // Metalink：解析出镜像列表后按普通多源任务下载
        let credential_origin = util::origin_of(&url).unwrap_or_default();
        let mut req = req;
        // Validate once before any Metalink URL rewriting, and retain normalized headers.
        req.headers = validate_custom_headers(&req.headers)?;
        if lower.ends_with(".metalink") || lower.ends_with(".meta4") {
            req = self.resolve_metalink(req, &url).await?;
        }
        let s = self.settings();

        // URL 自带 userinfo（user:pass@host）时自动剥离为凭据
        let (clean_url, url_user, url_pass) = split_url_userinfo(&req.url);
        let username = req.username.clone().filter(|s| !s.is_empty()).or(url_user);
        let password = req.password.clone().filter(|s| !s.is_empty()).or(url_pass);
        req.url = clean_url;
        req.username = username.clone();
        req.password = password.clone();
        // 认证归属 = 用户输入的原始地址。镜像、metalink 备源、跨域跳转都是别的
        // origin，默认收不到这组凭据（避免把 Cookie / 令牌发给第三方站点）。
        let cred_origin = credential_origin.clone();
        let cred_cookie = req.cookie.clone();
        let safe_headers = req.headers.clone();
        let creds = Creds::new(
            &cred_origin,
            cred_cookie.as_deref(),
            match (username.as_deref(), password.as_deref()) {
                (Some(u), p) => Some((u, p.unwrap_or(""))),
                _ => None,
            },
            &safe_headers,
        );

        let probe = match self.probe(&req.url, req.referer.as_deref(), creds).await {
            Ok(p) => p,
            Err(e) => {
                // 探测失败也建任务，标记错误便于用户重试
                let mut t = self.build_task(&req, ProbeInfo::default(), &s)?;
                t.auth_origin = credential_origin.clone();
                // 直连不通但开了镜像：用镜像的探测结果兜底建任务，
                // 否则「镜像加速」恰好在最需要它的时候用不上。
                if s.mirror_enabled {
                    let cands = crate::mirror::candidates(&t.url, &s);
                    let hits = self
                        .probe_mirrors(cands, req.referer.as_deref(), creds)
                        .await;
                    if let Some((_, info)) = hits.first() {
                        t.size = info.size;
                        t.etag = info.etag.clone();
                        t.supports_range = info.supports_range;
                        t.mirrors = hits.into_iter().map(|(u, _)| u).collect();
                        t.clear_error();
                        t.state = TaskState::Queued;
                        let scheduled = req.scheduled_at.filter(|&ms| ms > now_ms());
                        if scheduled.is_some() {
                            t.state = TaskState::Scheduled;
                            t.scheduled_at = scheduled;
                        }
                        self.insert_task(t.clone());
                        if scheduled.is_none() && s.auto_start {
                            let _ = self.resume(&t.id).await;
                        }
                        return Ok(t.id);
                    }
                }
                t.state = TaskState::Error;
                t.set_error(&e);
                self.insert_task(t.clone());
                return Ok(t.id);
            }
        };

        // metalink 解析出的镜像直接注入（不再二次校验）
        let metalink_mirrors = std::mem::take(&mut req.mirrors);
        let mut t = self.build_task(&req, probe, &s)?;
        t.auth_origin = credential_origin.clone();
        // 校验镜像：逐个探测，仅保留与主地址大小一致的镜像
        for m in &metalink_mirrors {
            let m = m.trim();
            if m.is_empty() || m == t.url {
                continue;
            }
            match self.probe(m, req.referer.as_deref(), creds).await {
                Ok(p) => {
                    let same_size = match (p.size, t.size) {
                        (Some(a), Some(b)) => a == b,
                        // 任一方大小未知则保守接受，靠 If-Range 兜底
                        _ => true,
                    };
                    if same_size {
                        t.mirrors.push(p.final_url);
                    }
                }
                Err(_) => continue,
            }
        }
        // 镜像加速：开启时给 GitHub / HuggingFace 之类站点附带候选镜像。
        // 并发探测，只保留「支持分段 + 大小一致 + ETag 一致」的镜像，
        // 否则 If-Range 校验会被镜像自己的 ETag 打回，浪费一次重试。
        if s.mirror_enabled && t.supports_range && t.mirrors.len() < 4 {
            let cands = crate::mirror::candidates(&t.url, &s);
            let main_size = t.size;
            let main_etag = t.etag.clone();
            let hits = self
                .probe_mirrors(cands, req.referer.as_deref(), creds)
                .await;
            for (m, info) in hits {
                // 只保留「同大小 + 同 ETag」的镜像，否则 If-Range 会被打回
                if let (Some(a), Some(b)) = (info.size, main_size) {
                    if a != b {
                        continue;
                    }
                }
                if let (Some(a), Some(b)) = (&info.etag, &main_etag) {
                    if !a.is_empty() && !b.is_empty() && a != b {
                        continue;
                    }
                }
                if m != t.url && !t.mirrors.contains(&m) && t.mirrors.len() < 4 {
                    t.mirrors.push(m);
                }
            }
        }
        let scheduled = req.scheduled_at.filter(|&ms| ms > now_ms());
        if scheduled.is_some() {
            t.state = TaskState::Scheduled;
            t.scheduled_at = scheduled;
        }
        self.insert_task(t.clone());
        if scheduled.is_none() && s.auto_start {
            let _ = self.resume(&t.id).await;
        }
        log::info!(
            "[task] 新建 {} 连接={} 大小={:?} 分段={} 镜像={}",
            t.id,
            t.connections,
            t.size,
            t.supports_range,
            t.mirrors.len()
        );
        Ok(t.id)
    }

    /// FTP / SFTP 任务：无 HTTP 探测，直接建任务
    async fn add_remote(self: &Arc<Self>, req: AddTaskRequest, url: String) -> Result<TaskId> {
        let s = self.settings();
        let kind = if url.to_lowercase().starts_with("sftp://") {
            TaskKind::Sftp
        } else {
            TaskKind::Ftp
        };
        // URL 自带凭据剥离
        let (clean_url, u, p) = split_url_userinfo(&url);
        let username = req
            .username
            .clone()
            .filter(|x| !x.is_empty())
            .or(u)
            .unwrap_or_else(|| "anonymous".into());
        let password = req
            .password
            .clone()
            .filter(|x| !x.is_empty())
            .or(p)
            .unwrap_or_else(|| "felldl@example.com".into());
        let mut r2 = req.clone();
        r2.url = clean_url;

        let file_name = util::filename_from_url(&r2.url).unwrap_or_else(|| "download".into());
        let probe = ProbeInfo {
            size: None,
            supports_range: true,
            file_name: Some(file_name),
            content_type: None,
            ..Default::default()
        };
        let mut t =
            self.build_task_with_auth(&r2, probe, &s, kind, Some(username), Some(password))?;
        t.supports_range = true;
        self.insert_task(t.clone());
        if s.auto_start {
            let _ = self.resume(&t.id).await;
        }
        Ok(t.id)
    }

    /// Metalink(.metalink/.meta4) 解析：提取全部 <url> 与文件名，
    /// 主 URL 建任务、其余 URL 注入镜像列表。
    async fn resolve_metalink(&self, mut req: AddTaskRequest, url: &str) -> Result<AddTaskRequest> {
        let safe_headers = validate_custom_headers(&req.headers)?;
        req.headers = safe_headers;
        let client = self.client_without_redirects(None, &self.settings.read().user_agent)?;
        let basic = match (req.username.as_deref(), req.password.as_deref()) {
            (Some(user), password) if !user.is_empty() => Some((user, password.unwrap_or(""))),
            _ => None,
        };
        let creds = Creds::new(url, req.cookie.as_deref(), basic, &req.headers);
        let response = send_with_credentials(
            &client,
            reqwest::Method::GET,
            url,
            reqwest::header::HeaderMap::new(),
            creds,
            "下载 metalink 文件失败",
        )
        .await?
        .error_for_status()
        .context("下载 metalink 文件失败")?;
        let text = response.text().await?;
        let (urls, name) = crate::metalink::parse(&text)
            .ok_or_else(|| anyhow!("metalink 内容无效或不含可用 URL"))?;
        if urls.is_empty() {
            bail!("metalink 中没有可用 URL");
        }
        if req
            .file_name
            .as_deref()
            .map(|s| s.trim().is_empty())
            .unwrap_or(true)
        {
            if let Some(n) = name {
                req.file_name = Some(util::sanitize_name(&n));
            }
        }
        req.url = urls[0].clone();
        req.mirrors = urls[1..].to_vec();
        Ok(req)
    }

    fn build_task(&self, req: &AddTaskRequest, probe: ProbeInfo, s: &Settings) -> Result<Task> {
        let kind = TaskKind::Http;
        let auth = (req.username.clone(), req.password.clone());
        self.build_task_with_auth(req, probe, s, kind, auth.0, auth.1)
    }

    fn build_task_with_auth(
        &self,
        req: &AddTaskRequest,
        probe: ProbeInfo,
        s: &Settings,
        kind: TaskKind,
        username: Option<String>,
        password: Option<String>,
    ) -> Result<Task> {
        let save_dir = req
            .save_dir
            .clone()
            .filter(|d| !d.trim().is_empty())
            .unwrap_or_else(|| s.download_dir.clone());

        let raw_name = req
            .file_name
            .clone()
            .filter(|n| !n.trim().is_empty())
            .or_else(|| probe.file_name.clone())
            .or_else(|| util::filename_from_url(&probe.final_url))
            .or_else(|| util::filename_from_url(&req.url))
            .unwrap_or_else(|| "download".into());
        let name = util::ensure_extension(
            &util::sanitize_name(&raw_name),
            probe.content_type.as_deref(),
        );
        let final_name = name.clone();

        // 分类：显式指定 > 规则自动归类；命中的分类可提供独立保存目录
        let category = req
            .category
            .clone()
            .filter(|c| !c.trim().is_empty())
            .or_else(|| classify_category(&final_name, &req.url, &s.categories));
        let save_dir = category
            .as_ref()
            .and_then(|cat| {
                s.categories
                    .iter()
                    .find(|c| &c.name == cat)
                    .and_then(|c| c.save_dir.clone().filter(|d| !d.trim().is_empty()))
            })
            .unwrap_or(save_dir);
        let _ = std::fs::create_dir_all(&save_dir);
        // 保存目录因分类规则变化时重新预占路径；create_new 保证并发下也不会撞名
        let path = util::reserve_path(Path::new(&save_dir), &final_name)
            .with_context(|| format!("无法在 {save_dir} 分配文件名"))?;

        Ok(Task {
            id: uuid::Uuid::new_v4().to_string(),
            url: probe.final_url.clone().if_empty_then(req.url.clone()),
            kind,
            mirrors: Vec::new(),
            file_name: path
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or(final_name),
            save_dir: save_dir.clone(),
            save_path: path.to_string_lossy().to_string(),
            size: probe.size,
            downloaded: 0,
            state: TaskState::Queued,
            error: None,
            error_code: None,
            retryable: None,
            connections: req
                .connections
                .unwrap_or(s.default_connections)
                .clamp(1, 64),
            segments: Vec::new(),
            supports_range: probe.supports_range,
            etag: probe.etag,
            last_modified: probe.last_modified,
            content_type: probe.content_type,
            referer: req.referer.clone(),
            headers: req.headers.clone(),
            cookie: req.cookie.clone(),
            // 凭据绑定用户输入的原始地址（不是重定向终址），镜像/跨域跳转拿不到
            auth_origin: util::origin_of(&req.url).unwrap_or_default(),
            user_agent: probe.ua.clone(),
            speed_limit: req.speed_limit.unwrap_or(0),
            scheduled_at: None,
            created_at: now_ms(),
            completed_at: None,
            speed: 0,
            peers: 0,
            upload_speed: 0,
            bt_info_hash: None,
            category,
            username,
            password,
            interval_secs: req.interval_secs,
            resume_anchor: None,
            checkpoint_at: None,
            rev: 0,
        })
    }

    fn insert_task(&self, t: Task) {
        let c = crate::creds::TaskCreds {
            cookie: t.cookie.clone(),
            password: t.password.clone(),
            headers: t.headers.clone(),
        };
        if !c.is_empty() {
            if let Err(e) = self.creds.set(&t.id, &c) {
                log::warn!("[creds] 保存任务 {} 的凭据失败：{e:#}", t.id);
            }
        }
        self.index_task(Runtime::new(t.clone()));
        let _ = self.store.save_task(&t);
        self.emit(EngineEvent::TaskUpdated(t));
    }

    /// 任务进内存索引（不落盘、不广播）。启动加载 / 新建 / 各协议内部共用。
    ///
    /// 索引是**派生数据**：`tasks` 表是唯一事实来源，这里只是给 tick 提供
    /// 「该关注谁」的捷径。因此索引短暂不一致不影响正确性（tick 会跳过查不到的 id）。
    pub(crate) fn index_task(&self, rt: Arc<Runtime>) {
        let (id, kind, state, sched, save_dir, file_name, save_path) = {
            let t = rt.task.lock();
            (
                t.id.clone(),
                t.kind,
                t.state,
                if t.state == TaskState::Scheduled {
                    t.scheduled_at
                } else {
                    None
                },
                t.save_dir.clone(),
                t.file_name.clone(),
                t.save_path.clone(),
            )
        };
        // 登记这个任务允许删除的产物；路径不自洽时不登记，删除阶段会被拒绝而不是照删
        self.paths.register(&id, &save_dir, &file_name, &save_path);
        if kind == TaskKind::Bt {
            self.bt_ids.lock().insert(id.clone());
        }
        if !state.is_terminal() {
            self.live.lock().insert(id.clone());
        }
        self.tasks.lock().insert(id.clone(), rt);
        if let Some(at) = sched {
            self.note_schedule(&id, at);
        }
        self.wake.notify_one();
    }

    /// 记一个定时到期点。允许重复/失效：`take_due_scheduled` 会按真实状态过滤。
    fn note_schedule(&self, id: &str, at_ms: i64) {
        self.sched_due
            .lock()
            .push(std::cmp::Reverse((at_ms, id.to_string())));
    }

    /// 取出所有已到点、且状态仍然有效的定时任务。
    fn take_due_scheduled(&self, now_ms: i64) -> Vec<TaskId> {
        let mut heap = self.sched_due.lock();
        let mut out = Vec::new();
        while let Some(std::cmp::Reverse((at, _))) = heap.peek() {
            let next_at = *at;
            if next_at > now_ms {
                break;
            }
            let Some(std::cmp::Reverse((_, id))) = heap.pop() else {
                break;
            };
            // 堆里的条目只是「候选」：用户可能改过时间、暂停或删了它。
            // 只认「状态仍是定时」且「时间已经到或已过」。
            //
            // 这里刻意**不**要求堆里的时间与 `scheduled_at` 精确相等：
            // 兜底重入堆用的延后时间、用户来回改时间，都会留下彼此不一致的条目，
            // 精确比对会把它们全当失效丢掉，表现就是「设了定时但没反应」。
            // 宁可多取一次——取出后调用方会推进状态，重复条目下一轮自然不满足条件。
            let valid = self
                .tasks
                .lock()
                .get(&id)
                .map(|rt| {
                    let t = rt.task.lock();
                    t.state == TaskState::Scheduled
                        && t.scheduled_at.map(|at| at <= now_ms).unwrap_or(false)
                })
                .unwrap_or(false);
            if valid {
                out.push(id);
            }
        }
        out.sort();
        out
    }

    /// 定时任务被取出堆之后，如果状态仍是 `Scheduled`，把它重新放回堆。
    ///
    /// 为什么需要：`take_due_scheduled` 是「pop 即消费」，条目一旦取出就不再保留。
    /// 正常情况下紧接着的 `resume` 会把任务推成 Probing/Queued，堆条目也没用了；
    /// 但只要有一条异常路径让任务停在 `Scheduled`（例如已经被别的路径占住 running、
    /// 或 resume 直接因状态提前返回），这个定时任务就**永久**不会再触发——
    /// 堆里没有它、`scheduled_at` 又已经过去，UI 上看起来就是「设了定时但没反应」。
    ///
    /// 延后 `retry_after_ms` 再判，避免立刻重入造成每 500ms 空转一次。
    /// 返回是否重新入堆（便于测试断言）。
    fn requeue_if_still_scheduled(&self, id: &str, retry_after_ms: i64) -> bool {
        let pending = self.tasks.lock().get(id).cloned().and_then(|rt| {
            let t = rt.task.lock();
            if t.state == TaskState::Scheduled {
                t.scheduled_at
            } else {
                None
            }
        });
        match pending {
            Some(at) => {
                self.note_schedule(id, at.max(now_ms() + retry_after_ms));
                true
            }
            None => false,
        }
    }

    /// 有没有「需要每 500ms 跟进」的活：在跑的、排队的、等重试的。
    ///
    /// 暂停、定时、错误态都不算——它们不产生进度，只能被事件推着走。
    fn has_active_work(&self) -> bool {
        if self.retry_waiting() > 0 {
            return true;
        }
        let ids: Vec<TaskId> = self.live.lock().iter().cloned().collect();
        let map = self.tasks.lock();
        for id in ids {
            let Some(rt) = map.get(&id) else { continue };
            if *rt.running.lock() {
                return true;
            }
            if matches!(
                rt.task.lock().state,
                TaskState::Queued | TaskState::Probing | TaskState::Downloading
            ) {
                return true;
            }
        }
        false
    }

    /// 这一轮该等多久。
    ///
    /// - 有活：500ms（进度、速度、落盘节流都靠它）
    /// - 只剩定时任务：睡到最近一个到期点（封顶 30s）
    /// - 什么都没有：30s 兜底，同时等 `wake` 事件
    pub fn next_tick_delay(&self) -> std::time::Duration {
        const ACTIVE: std::time::Duration = std::time::Duration::from_millis(500);
        const IDLE_MAX: std::time::Duration = std::time::Duration::from_secs(30);
        if self.has_active_work() {
            return ACTIVE;
        }
        if let Some(std::cmp::Reverse((at, _))) = self.sched_due.lock().peek() {
            let now = now_ms();
            if *at > now {
                let ms = (*at - now) as u64;
                return std::time::Duration::from_millis(ms.clamp(50, 30_000));
            }
        }
        IDLE_MAX
    }

    /// 任务离开内存索引（删除 / 清空已完成）。
    fn unindex_task(&self, id: &str) {
        self.tasks.lock().remove(id);
        self.live.lock().remove(id);
        self.bt_ids.lock().remove(id);
        self.paths.release(id);
    }

    /// 状态变化后同步活跃索引：终态移出，其余（含暂停）留在里面。
    ///
    /// 暂停的任务留在索引里是有意的：tick 的「首次快照」逻辑靠它补发状态，
    /// 而数量级上暂停任务通常很少，代价可忽略。
    pub(crate) fn sync_live(&self, id: &str, state: TaskState) {
        let mut live = self.live.lock();
        if state.is_terminal() {
            live.remove(id);
        } else {
            live.insert(id.to_string());
        }
    }

    // ───────────────────────── 探测 ─────────────────────────

    /// 探测：先取大小 / 是否支持分段 / 文件名。
    ///
    /// 注意 UA 回退：不少镜像站（如清华 TUNA）的反盗链会直接 403 掉
    /// 「浏览器 UA + Range」的请求。配置的 UA 被拒时会自动回退到下载器 UA。
    /// 并发探测镜像候选（每个 5 秒上限），返回可用的 (镜像地址, 探测信息)
    /// 并发探测镜像候选（每个 5 秒上限），返回可用的 (镜像地址, 探测信息)。
    /// 镜像通常跨域，`creds` 只会在与原始 origin 一致时才生效。
    async fn probe_mirrors(
        &self,
        cands: Vec<String>,
        referer: Option<&str>,
        creds: Creds<'_>,
    ) -> Vec<(String, ProbeInfo)> {
        if cands.is_empty() {
            return Vec::new();
        }
        let futs = cands.into_iter().take(3).map(|m| async move {
            let info = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                self.probe(&m, referer, creds),
            )
            .await
            .ok()?
            .ok()?;
            if !info.supports_range {
                return None;
            }
            Some((m, info))
        });
        futures_util::future::join_all(futs)
            .await
            .into_iter()
            .flatten()
            .collect()
    }

    async fn probe(&self, url: &str, referer: Option<&str>, creds: Creds<'_>) -> Result<ProbeInfo> {
        let uas = self.probe_uas();
        let mut last_err = None;
        for ua in &uas {
            match self.probe_with_ua(url, referer, ua, creds).await {
                Ok(info) => return Ok(info),
                Err(e) => {
                    let retriable = {
                        let m = format!("{e:#}");
                        m.contains("403") || m.contains("拒绝访问")
                    };
                    last_err = Some(e);
                    if !retriable {
                        break;
                    }
                }
            }
        }
        Err(last_err.unwrap_or_else(|| anyhow!("探测失败")))
    }

    /// 候选 UA 列表：用户配置的优先，其后是下载器 UA 兜底
    fn probe_uas(&self) -> Vec<String> {
        let s = self.settings.read();
        let mut v = vec![s.user_agent.clone()];
        for ua in [FALLBACK_UA, "curl/8.5.0"] {
            if !v.iter().any(|x| x == ua) {
                v.push(ua.to_string());
            }
        }
        v
    }

    async fn probe_with_ua(
        &self,
        url: &str,
        referer: Option<&str>,
        ua: &str,
        creds: Creds<'_>,
    ) -> Result<ProbeInfo> {
        let client = self.client_without_redirects(None, ua)?;
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(
            RANGE,
            reqwest::header::HeaderValue::from_static("bytes=0-1"),
        );
        headers.insert(
            reqwest::header::ACCEPT_ENCODING,
            reqwest::header::HeaderValue::from_static("identity"),
        );
        if let Some(r) = referer {
            headers.insert(
                REFERER,
                reqwest::header::HeaderValue::from_str(r).context("Referer 无效")?,
            );
        }
        // Cross-origin hops are handled manually, with credentials rebuilt per destination.
        let resp = send_with_credentials(
            &client,
            reqwest::Method::GET,
            url,
            headers,
            creds,
            "连接服务器失败",
        )
        .await?;
        let status = resp.status();
        let h = resp.headers();

        let mut info = ProbeInfo {
            final_url: resp.url().to_string(),
            content_type: h
                .get(CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .map(|s| s.to_string()),
            etag: h
                .get(ETAG)
                .and_then(|v| v.to_str().ok())
                .map(|s| s.trim_matches('"').to_string()),
            last_modified: h
                .get(LAST_MODIFIED)
                .and_then(|v| v.to_str().ok())
                .map(|s| s.to_string()),
            ..Default::default()
        };
        info.ua = Some(ua.to_string());
        info.file_name = h
            .get(CONTENT_DISPOSITION)
            .and_then(|v| v.to_str().ok())
            .and_then(util::filename_from_disposition);

        if status == StatusCode::PARTIAL_CONTENT {
            info.supports_range = true;
            if let Some(cr) = h.get(CONTENT_RANGE).and_then(|v| v.to_str().ok()) {
                if let Some((_, _, total)) = util::parse_content_range(cr) {
                    info.size = total;
                }
            }
        } else if status == StatusCode::RANGE_NOT_SATISFIABLE {
            info.size = Some(0);
            info.supports_range = true;
        } else if status.is_success() {
            info.size = h
                .get(CONTENT_LENGTH)
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.parse::<u64>().ok());
            info.supports_range = h
                .get(ACCEPT_RANGES)
                .and_then(|v| v.to_str().ok())
                .map(|v| v.eq_ignore_ascii_case("bytes"))
                .unwrap_or(false)
                && info.size.unwrap_or(0) > 0;
        } else if status == StatusCode::NOT_FOUND {
            return Err(FellError::http(404, "服务器返回 404，文件不存在").into());
        } else if status == StatusCode::FORBIDDEN || status == StatusCode::UNAUTHORIZED {
            return Err(FellError::http(
                status.as_u16(),
                format!(
                    "服务器拒绝访问（{}），可能需要 Referer / Cookie",
                    status.as_u16()
                ),
            )
            .into());
        } else {
            return Err(FellError::http(
                status.as_u16(),
                format!("服务器返回异常状态 {}", status.as_u16()),
            )
            .into());
        }
        Ok(info)
    }

    // ───────────────────────── 状态控制 ─────────────────────────

    pub async fn pause(&self, id: &str) -> Result<()> {
        let Some(rt) = self.tasks.lock().get(id).cloned() else {
            bail!("任务不存在");
        };
        // 用户按了暂停，就不再自动把它拉起来——否则「暂停」在退避期满后被自己推翻
        self.retries.lock().clear(id);
        // BT 任务走 rqbit 会话暂停
        if rt.task.lock().kind == TaskKind::Bt {
            self.bt_pause(&rt).await;
            return Ok(());
        }
        rt.cancel.lock().cancel();
        // 等下载线程真正退出，避免 pause 与 resume 交叉写状态
        let waited = std::time::Instant::now();
        while *rt.running.lock() && waited.elapsed() < std::time::Duration::from_secs(5) {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        // 用户操作代表最新意图：用当前代号写入，不会被超时未停的 worker 回退
        let generation = rt.current_generation();
        let active = {
            let t = rt.task.lock();
            t.state.is_active() || t.state == TaskState::Queued || t.state == TaskState::Scheduled
        };
        if active {
            let dl = rt.downloaded.load(Ordering::Relaxed);
            self.commit_state(&rt, generation, TaskState::Paused, |t| {
                t.speed = 0;
                t.downloaded = dl;
            });
        }
        Ok(())
    }

    pub async fn resume(self: &Arc<Self>, id: &str) -> Result<()> {
        // 用户手动「继续/重试」= 重新给满自动重试预算（他明确表达了「再试试」）
        self.retries.lock().clear(id);
        self.resume_impl(id).await
    }

    async fn resume_impl(self: &Arc<Self>, id: &str) -> Result<()> {
        let Some(rt) = self.tasks.lock().get(id).cloned() else {
            bail!("任务不存在");
        };
        // 从「睡着」到「有活」：叫醒 tick 切回 500ms 节奏
        self.wake.notify_one();
        // 已完成或正在运行则忽略
        {
            let t = rt.task.lock();
            if t.state == TaskState::Completed {
                return Ok(());
            }
        }
        if *rt.running.lock() {
            return Ok(());
        }
        // BT 任务走 rqbit 会话恢复（自行管理 running 状态）
        if rt.task.lock().kind == TaskKind::Bt {
            self.bt_resume(&rt).await;
            return Ok(());
        }
        // 非 BT：先原子占位，避免并发 resume / 并发泵把同一任务启动两次
        // （两次 run_task 会同时写同一个文件并互相覆盖）
        {
            let mut g = rt.running.lock();
            if *g {
                return Ok(());
            }
            *g = true;
        }
        // 并发闸门：统计「其他」正在运行的任务数。
        // 只数活跃索引里的（完成/出错的任务不可能在跑），历史再多也不影响这里。
        let active_others = {
            let live = self.live.lock();
            let map = self.tasks.lock();
            live.iter()
                .filter(|k| k.as_str() != id)
                .filter(|k| map.get(*k).map(|r| *r.running.lock()).unwrap_or(false))
                .count()
        };
        let max = self.settings.read().max_concurrent_tasks.max(1);
        if active_others >= max {
            // 释放占位并转入排队
            *rt.running.lock() = false;
            let generation = rt.current_generation();
            self.commit_state(&rt, generation, TaskState::Queued, |t| t.clear_error());
            return Ok(());
        }

        // 每次开工都换新 token，保证上一次暂停的取消信号不影响本轮
        let new_cancel = CancellationToken::new();
        *rt.cancel.lock() = new_cancel.clone();
        // 新的一代：上一代 worker 若还活着（暂停超时），它的收尾从此一律被丢弃
        let generation = rt.next_generation();
        self.commit_state(&rt, generation, TaskState::Probing, |t| {
            t.clear_error();
            t.speed = 0;
        });

        let engine = self.clone();
        let id2 = id.to_string();
        let handle = tokio::spawn(async move {
            let res = engine.clone().run_task(&id2, generation, new_cancel).await;
            if let Err(e) = res {
                engine.fail_task(&id2, Some(generation), &e);
            }
        });
        // 存句柄供 cancel 主动 join；旧句柄可能还挂着（上一代超时未退），直接丢弃即可
        *rt.worker.lock() = Some(handle);
        Ok(())
    }

    /// 取消：中断并删除任务（保留已下载文件可选）
    pub async fn cancel(&self, id: &str, delete_file: bool) -> Result<()> {
        let Some(rt) = self.tasks.lock().get(id).cloned() else {
            bail!("任务不存在");
        };
        let is_bt = rt.task.lock().kind == TaskKind::Bt;
        // BT 任务先从 rqbit 会话移除；文件删除交给 rqbit 按其受控文件清单处理，
        // 不能再用通用的路径递归删除（顶层名可能对应原有同名目录）。
        // 从这一刻起该任务只允许「消失」：worker 收尾时的暂停/错误写入与事件都被丢弃
        rt.deleting.store(true, Ordering::SeqCst);
        if is_bt {
            self.bt_remove(&rt, delete_file).await;
        } else {
            rt.cancel.lock().cancel();
            // 主动 join：等在途 worker 真正退出再删文件。Windows 上句柄没关时删除会失败，
            // 结果是「任务删了，目录里还留着一个 .part」；Unix 上也避免删完又被写回。
            // 以前靠轮询 `running` 归零间接判断，但 `running=false` 只说明「逻辑上收工」，
            // 句柄真的关掉才算收工。有界等待（3 秒），卡在阻塞 IO 里的 worker 不会把 UI 拖死；
            // 超时后照常继续，正确性由运行代号 + 存储墓碑保证。
            let handle = rt.worker.lock().take();
            match handle {
                Some(h) => {
                    if tokio::time::timeout(std::time::Duration::from_secs(3), h)
                        .await
                        .is_err()
                    {
                        log::warn!("[cancel] worker 3 秒内未退出，改由运行代号 + 墓碑兜底");
                    }
                }
                None => {
                    // 没有句柄（进程重启后恢复、还没开过工）：退回轮询，行为与以前一致
                    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
                    while *rt.running.lock() && std::time::Instant::now() < deadline {
                        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                    }
                }
            }
        }
        // 让在途 worker 立即作废：删除后它的任何状态写入 / 事件广播都被丢弃，
        // 否则用户删掉的任务会以「暂停中」的身份重新出现在列表和磁盘上。
        rt.next_generation();
        let (path, save_dir, file_name) = {
            let t = rt.task.lock();
            (t.save_path.clone(), t.save_dir.clone(), t.file_name.clone())
        };
        // 归属清单必须在 unindex（会清掉登记）之前取：登记值是创建时的路径，
        // 任务 JSON 后来被改成什么都不影响它。
        let owned = self.paths.allowed(id, &save_dir, &file_name, &path);
        self.unindex_task(id);
        // 任务已经不存在了，排期必须一起清：否则 tick 会对着一个死 id 反复「重试」
        self.retries.lock().clear(id);
        if let Err(e) = self.store.delete_task(id) {
            // 删不掉就明说：否则重启后这个任务会重新出现，用户只会觉得「删了又回来」
            self.emit(EngineEvent::Notice(format!("任务记录未能删除：{e}")));
        }
        // 凭据一起删，避免库文件随历史任务无限增长
        if let Err(e) = self.creds.remove(id) {
            log::warn!("[creds] 删除任务 {id} 的凭据失败：{e:#}");
        }
        if delete_file && !is_bt {
            match owned {
                Some(files) => remove_files(&files).await,
                None => self.emit(EngineEvent::Notice(format!(
                    "任务的保存路径与记录不一致，已跳过删除文件：{path}"
                ))),
            }
        }
        self.paths.release(id);
        self.emit(EngineEvent::TaskRemoved(id.to_string()));
        Ok(())
    }

    pub async fn remove(&self, id: &str) -> Result<()> {
        self.cancel(id, false).await
    }

    /// 批量操作：逐条执行并收集成功/失败明细。
    ///
    /// 为什么不在 UI 里 for 循环调单条命令：那样「部分失败」只能靠 N 次 toast，
    /// 用户看不出哪几条没成功；而批量删除几十条时，中间一条失败也不该中断其余操作。
    /// 这里一次返回 `ok / failed`，失败项带结构化 code 与 retryable，前端可以
    /// 只保留失败项选中状态并给「重试失败项」。
    ///
    /// 语义与单条命令完全一致（同一套 pause/resume/cancel），不做任何额外状态推断。
    pub async fn batch(
        self: &Arc<Self>,
        op: BatchOp,
        ids: &[String],
        delete_file: bool,
    ) -> BatchReport {
        let mut report = BatchReport::default();
        // 去重但保序：同一 id 出现两次时，第二次是对已暂停任务再暂停（无害但会多一次落盘）
        let mut seen = std::collections::HashSet::new();
        for id in ids {
            if !seen.insert(id.as_str()) {
                continue;
            }
            if !self.tasks.lock().contains_key(id) {
                report.failed.push(BatchFailure {
                    id: id.clone(),
                    code: "task.not_found".into(),
                    message: "任务不存在（可能已被其它窗口删除）".into(),
                    retryable: false,
                });
                continue;
            }
            let r = match op {
                BatchOp::Pause => self.pause(id).await,
                BatchOp::Resume => self.resume(id).await,
                BatchOp::Remove => self.cancel(id, delete_file).await,
            };
            match r {
                Ok(()) => report.ok.push(id.clone()),
                Err(e) => {
                    let info = crate::error::classify(&e);
                    report.failed.push(BatchFailure {
                        id: id.clone(),
                        code: match op {
                            BatchOp::Pause => "task.pause_failed",
                            BatchOp::Resume => "task.resume_failed",
                            BatchOp::Remove => "task.remove_failed",
                        }
                        .into(),
                        message: format!("{e:#}"),
                        // 删除失败的常见原因是文件被占用/权限；网络类失败重试有意义
                        retryable: info.retryable,
                    });
                }
            }
        }
        report
    }

    /// 清空已完成
    pub async fn clear_completed(&self) {
        let entries: Vec<(String, bool)> = {
            let map = self.tasks.lock();
            map.iter()
                .filter(|(_, r)| r.task.lock().state == TaskState::Completed)
                .map(|(k, r)| (k.clone(), r.task.lock().kind == TaskKind::Bt))
                .collect()
        };
        for (id, is_bt) in entries {
            // BT 任务先从 rqbit 会话移除，否则种子会留在后台继续做种、
            // 且 UI 已不可见（资源泄漏）
            if is_bt {
                let rt = { self.tasks.lock().get(&id).cloned() };
                if let Some(rt) = rt {
                    self.bt_remove(&rt, false).await;
                }
            }
            self.unindex_task(&id);
            if let Err(e) = self.store.delete_task(&id) {
                self.emit(EngineEvent::Notice(format!("任务记录未能删除：{e}")));
            }
            self.emit(EngineEvent::TaskRemoved(id));
        }
    }

    /// 任务状态的**唯一**写入口：状态迁移、落盘与广播都在这里发生。
    ///
    /// `generation` 是本次运行的代号（`Runtime::next_generation` 分配）。
    /// 下列任一情况直接丢弃（不写盘、不广播），返回 `false`：
    /// - 这一代已被新的运行 / 取消取代 —— 旧 worker 的迟到快照不得改状态；
    /// - 任务已被删除（store 墓碑）—— 否则删除后任务会复活；
    /// - 状态机拒绝的迁移（例如已完成被打回暂停）。
    fn commit_state<F>(&self, rt: &Arc<Runtime>, generation: u64, to: TaskState, apply: F) -> bool
    where
        F: FnOnce(&mut Task),
    {
        if !rt.is_current(generation) || rt.deleting.load(Ordering::SeqCst) {
            return false;
        }
        let mut t = rt.task.lock();
        if self.store.is_dead(&t.id) {
            return false;
        }
        if !t.state.can_transition(to) {
            log::warn!(
                "[state] 拒绝迁移 {:?} -> {:?}（任务 {}，已是过期写入）",
                t.state,
                to,
                t.id
            );
            return false;
        }
        apply(&mut t);
        t.state = to;
        t.rev = rt.bump_rev();
        let snap = t.clone();
        drop(t);
        // 活跃索引跟着状态走：完成/出错后不再参与 tick（历史再长也不拖慢后台循环）
        self.sync_live(&snap.id, to);
        // 持久化失败必须可见：否则界面显示「已暂停」，重启后却回到下载中
        if let Err(e) = self.store.save_task(&snap) {
            self.emit(EngineEvent::Notice(format!("任务状态未能保存：{e}")));
        }
        self.emit(EngineEvent::TaskUpdated(snap));
        true
    }

    /// 热路径进度落盘（FTP / SFTP / BT）：**取快照与入队必须在同一把任务锁内**，
    /// 且只在「仍处于下载中」时写。
    ///
    /// 否则 pause() 刚写下的 Paused 会被一条并发产生的 Downloading 快照覆盖，
    /// 用户看到「暂停中却还在下载」，重启后状态也会回跳到下载中。
    pub(crate) fn persist_progress(&self, rt: &Arc<Runtime>) {
        let mut t = rt.task.lock();
        t.downloaded = rt.downloaded.load(Ordering::Relaxed);
        t.rev = rt.bump_rev();
        if t.state == TaskState::Downloading {
            self.store.enqueue_save_owned(t.clone());
        }
    }

    /// 记录失败。`generation = None` 表示调用方自管生命周期（BT 会话），
    /// 按当前代处理——它没有「旧 worker 迟到」的问题，取消会直接从 map 移除。
    pub(crate) fn fail_task(&self, id: &str, generation: Option<u64>, err: &anyhow::Error) {
        let Some(rt) = self.tasks.lock().get(id).cloned() else {
            return;
        };
        let generation = generation.unwrap_or_else(|| rt.current_generation());
        let dl = rt.downloaded.load(Ordering::Relaxed);

        // 先决定要不要排自动重试，再写状态：重试信息要跟错误文案一起落到同一份快照里，
        // 否则界面会先闪一个「没有下文的错误」，下一轮才变成「2 秒后重试」。
        // 删除中的任务不排（用户已经不要它了），不可重试的错误也不排（404 再试也没用）。
        let attempt = if rt.deleting.load(Ordering::SeqCst) {
            None
        } else {
            let info = crate::error::classify(err);
            if info.retryable {
                // 断网时排期照挂，但不计入重试预算（on_failure 内部区分）
                self.retries.lock().on_failure(
                    id,
                    std::time::Instant::now(),
                    self.network_available(),
                )
            } else {
                self.retries.lock().clear(id);
                None
            }
        };

        self.commit_state(&rt, generation, TaskState::Error, |t| {
            t.set_error(err);
            t.speed = 0;
            t.downloaded = dl;
            if let Some(n) = attempt {
                // 把「会不会自己好」写进人话：用户看到这句就不会急着去点重试
                let wait = crate::retry::backoff_secs(n);
                let tail = if self.network_available() {
                    format!(
                        "（第 {n}/{} 次自动重试将在 {wait} 秒后）",
                        crate::retry::MAX_ATTEMPTS
                    )
                } else {
                    format!(
                        "（第 {n}/{} 次将在网络恢复后重试）",
                        crate::retry::MAX_ATTEMPTS
                    )
                };
                if let Some(msg) = t.error.take() {
                    t.error = Some(format!("{msg}{tail}"));
                }
            }
        });
        log::warn!("[task] {} 失败：{err:#}", id);
        if rt.is_current(generation) {
            *rt.running.lock() = false;
        }
    }

    // ───────────────────────── 主下载流程 ─────────────────────────

    /// 续传前核对「磁盘上的文件还是不是上次那个文件」。
    ///
    /// `Segment::done` 只是数字，没有任何文件证据：文件被删、被截短、或被同名文件
    /// 替换后，进度仍声称已下完若干 MB，续传会直接跳过这些分片，最后拿到一个
    /// 稀疏文件冒充完成品。这里用保存进度时记录的身份锚点（长度 + 创建时间）核对，
    /// 对不上就把进度整体作废并截断文件，强制从头下载。
    ///
    /// 返回 `true` = 可以按现有进度续传；`false` = 进度已作废（调用方必须从 0 开始）。
    fn verify_resume(&self, rt: &Arc<Runtime>, path: &Path) -> bool {
        let (anchor, has_progress) = {
            let t = rt.task.lock();
            let progress = t.downloaded > 0 || t.segments.iter().any(|s| s.done > 0);
            (t.resume_anchor.clone(), progress)
        };
        if !has_progress {
            return true;
        }
        let ok = match (&anchor, util::file_anchor(path)) {
            (Some(a), Some(cur)) => a.still_matches(&cur),
            // 老任务没有锚点 / 文件已不存在：一律不采信
            _ => false,
        };
        if ok {
            return true;
        }
        self.invalidate_progress(rt, path, "本地文件已变更，断点进度已作废，将从头重新下载");
        false
    }

    /// 作废断点：清分片、清字节数、截断文件（保留文件名占位以便继续占用），
    /// 并把原因作为提示推给界面。幂等，可重复调用。
    fn invalidate_progress(&self, rt: &Arc<Runtime>, path: &Path, reason: &str) {
        let notice = {
            let mut t = rt.task.lock();
            let lost = t.downloaded;
            let name = t.file_name.clone();
            t.segments.clear();
            t.downloaded = 0;
            t.resume_anchor = None;
            (lost > 0).then(|| format!("{reason}（{name}，已丢弃 {lost} 字节进度）"))
        };
        rt.downloaded.store(0, Ordering::Relaxed);
        if let Ok(f) = OpenOptions::new().write(true).open(path) {
            let _ = f.set_len(0);
        }
        if let Some(msg) = notice {
            self.emit(EngineEvent::Notice(msg));
        }
    }

    /// 续传前核对「远端还是不是上次那个文件」。
    ///
    /// 本地锚点只能证明「磁盘上那堆字节没被动过」，证明不了「它们还属于同一个远端实体」：
    /// 断点期间发布方重新打包（长度不变、内容变了）是很常见的情形，续传会把新旧两份
    /// 字节拼成一个长度正确、内容错乱的文件。这里用一次探测比对 ETag 与总长度，
    /// 不一致就作废旧进度、换用新的实体信息重新下载。
    ///
    /// 探测失败（网络抖动 / 站点临时拒绝）不毁断点：退回本地锚点判断，
    /// 后续 `If-Range` 与 206 的 ETag 比对仍会兜一层。
    async fn verify_remote(&self, rt: &Arc<Runtime>, path: &Path) -> bool {
        let snap = {
            let t = rt.task.lock();
            let progress = t.downloaded > 0 || t.segments.iter().any(|s| s.done > 0);
            if !progress || t.etag.is_none() {
                return true;
            }
            t.clone()
        };
        let prev_etag = snap.etag.clone().unwrap_or_default();
        let ua = snap
            .user_agent
            .clone()
            .unwrap_or_else(|| self.settings.read().user_agent.clone());
        let info = match self
            .probe_with_ua(
                &snap.url,
                snap.referer.as_deref(),
                &ua,
                Creds::from_task(&snap),
            )
            .await
        {
            Ok(i) => i,
            Err(_) => return true,
        };

        let mut changed = false;
        if let Some(cur) = info.etag.as_deref() {
            if !cur.is_empty() && cur != prev_etag {
                changed = true;
            }
        }
        if let (Some(a), Some(b)) = (snap.size, info.size) {
            if a != b {
                changed = true;
            }
        }
        if !changed {
            return true;
        }
        // 换用新的实体信息，避免下一轮又按旧长度/旧 ETag 发请求
        {
            let mut t = rt.task.lock();
            t.etag = info.etag.clone();
            if let Some(sz) = info.size {
                t.size = Some(sz);
            }
            if info.supports_range {
                t.supports_range = true;
            }
        }
        self.invalidate_progress(rt, path, "远端文件已变化，断点进度已作废，将重新下载");
        false
    }

    /// 落暂停断点：状态 / 字节数 / 速度写入并立即持久化（幂等，可多次调用）。
    ///
    /// `generation` 必须是当前运行的代号：过期 worker（超时未停、已被恢复/取消）
    /// 调到这里时既不落盘也不清 `running`，否则会覆盖用户刚做的决定。
    pub(crate) fn save_paused(&self, rt: &Arc<Runtime>, generation: u64) {
        if !rt.is_current(generation) {
            return;
        }
        let dl = rt.downloaded.load(Ordering::Relaxed);
        self.commit_state(rt, generation, TaskState::Paused, |t| {
            t.speed = 0;
            t.downloaded = dl;
        });
        // 状态写被状态机拒绝（例如已完成）时也要放开并发槽
        if rt.is_current(generation) {
            *rt.running.lock() = false;
        }
    }

    async fn run_task(
        self: Arc<Self>,
        id: &str,
        generation: u64,
        cancel: CancellationToken,
    ) -> Result<()> {
        let rt = self
            .tasks
            .lock()
            .get(id)
            .cloned()
            .ok_or_else(|| anyhow!("任务不存在"))?;
        // 所有退出路径统一清理运行标记（幂等：finish_task / fail_task 已经清过也没关系）。
        // 只清自己这一代：恢复后的新 worker 不能被旧 worker 的收尾误伤。
        let _running_guard = RunningGuard {
            rt: rt.clone(),
            generation,
        };

        // FTP / SFTP 单流下载分支
        {
            let kind = rt.task.lock().kind;
            if kind == TaskKind::Ftp || kind == TaskKind::Sftp {
                self.commit_state(&rt, generation, TaskState::Downloading, |t| {
                    t.clear_error();
                    t.speed = 0;
                });
                return crate::remote::download(self.clone(), rt, generation, &cancel).await;
            }
        }

        // HLS（m3u8）：必须走分片 runner，否则会被当成普通文件把播放列表本身下下来
        if rt.task.lock().kind == TaskKind::Hls {
            let url = { rt.task.lock().url.clone() };
            let client = self.client(None)?;
            let media = crate::grab::parse_hls(&client, &url).await?;
            // 分片流无法按字节对齐续传，恢复时从 0 重写（truncate）
            rt.downloaded.store(0, Ordering::Relaxed);
            self.commit_state(&rt, generation, TaskState::Downloading, |t| {
                t.clear_error();
                t.speed = 0;
                t.downloaded = 0;
            });
            return match self
                .clone()
                .hls_run(&rt, generation, &media, &client, &cancel)
                .await
            {
                // 用户取消：落暂停并保存进度，不能当成错误。
                // 必须走 save_paused：它会清 `running`，否则并发槽被永久占住，
                // 下一轮 resume 会被「已在运行」直接吞掉（HLS 只能暂停一次）。
                Err(_) if cancel.is_cancelled() => {
                    self.save_paused(&rt, generation);
                    Ok(())
                }
                other => other,
            };
        }

        // 探测信息在 verify_remote 之后要重新读一次，这里只取不受影响的部分
        let (url, save_path, conns, task_ua) = {
            let t = rt.task.lock();
            (
                t.url.clone(),
                t.save_path.clone(),
                t.connections,
                t.user_agent.clone(),
            )
        };

        // 写入永远落在 `<最终名>.part`，完成时才 rename 成最终名：
        // 这样暂停/中断/失败都不会在目录里留下一个「看起来已完成」的半成品。
        let local_path = std::path::PathBuf::from(&save_path);
        let work_path = util::part_path(&local_path);
        migrate_legacy_part(&local_path, &work_path);

        // 续传前先核对本地文件身份：被删除 / 截短 / 替换过，旧分片进度一律作废，
        // 否则会跳过“已完成”的分片，留下一个稀疏文件冒充完成品。
        self.verify_resume(&rt, &work_path);
        // 再核对远端实体：断点期间服务器换了包，续传会把新旧字节拼成「长度对、内容错」的文件。
        // 作废后分片会被重新规划，所以下面要重新读取探测信息。
        self.verify_remote(&rt, &work_path).await;
        let (total, supports_range) = {
            let t = rt.task.lock();
            (t.size, t.supports_range)
        };

        // 若之前没有分片信息，则规划分片
        let need_plan = {
            let t = rt.task.lock();
            t.segments.is_empty()
        };
        if need_plan {
            let segs = plan_segments(total, supports_range, conns);
            let mut t = rt.task.lock();
            t.segments = segs;
        }

        self.commit_state(&rt, generation, TaskState::Downloading, |t| {
            t.clear_error();
        });

        // 大小未知、0 字节、或明确不支持分段 → 单流下载
        if total.unwrap_or(0) == 0 || !supports_range {
            // 返回 false 表示用户取消（已保存断点），不能当作下载完成
            let completed = self.run_stream_single(&rt, generation, &cancel).await?;
            if !completed {
                return Ok(());
            }
            {
                let mut t = rt.task.lock();
                if t.size.is_none() {
                    t.size = Some(rt.downloaded.load(Ordering::Relaxed));
                }
            }
            self.finish_task(&rt, generation)?;
            return Ok(());
        }

        // 预分配文件（续传时不能截断）
        let file = Arc::new(
            OpenOptions::new()
                .create(true)
                .truncate(false)
                .write(true)
                .read(true)
                .open(&work_path)
                .with_context(|| format!("无法创建文件: {}", work_path.display()))?,
        );
        let meta_len = file.metadata()?.len();
        if meta_len < total.unwrap() {
            file.set_len(total.unwrap())?;
        }
        // 记录本次进度对应的文件身份，供下次续传核对
        {
            let mut t = rt.task.lock();
            t.resume_anchor = util::file_anchor(&work_path);
        }

        // 起始已下载量
        let already: u64 = {
            let t = rt.task.lock();
            t.segments.iter().map(|s| s.done.min(s.len())).sum()
        };
        rt.downloaded.store(already, Ordering::Relaxed);
        if already >= total.unwrap() {
            self.finish_task(&rt, generation)?;
            return Ok(());
        }

        let client = {
            let ua = task_ua
                .clone()
                .unwrap_or_else(|| self.settings.read().user_agent.clone());
            self.client_without_redirects(None, &ua)?
        };
        let s = self.settings();
        // 复用 Runtime 中的任务限速器（若已有），以便运行中调速度能即时生效
        let task_limiter = {
            let existing = rt.task_limiter.lock().clone();
            match existing {
                Some(l) => {
                    l.set_limit(rt.task.lock().speed_limit);
                    l
                }
                None => {
                    let l = Arc::new(RateLimiter::new(rt.task.lock().speed_limit));
                    *rt.task_limiter.lock() = Some(l.clone());
                    l
                }
            }
        };
        // 注意：不要在这里用 settings 覆盖全局限速器，update_settings 已经负责同步，
        // 否则用户在下载途中调整限速会被旧值冲掉。
        let _ = &s;

        let (tx, mut rx) = tokio::sync::mpsc::channel::<(usize, u64)>(256);
        let mut set: JoinSet<Result<()>> = JoinSet::new();

        let segs: Vec<Segment> = { rt.task.lock().segments.clone() };
        let pending: Vec<Segment> = segs.into_iter().filter(|s| !s.is_done()).collect();
        let seg_count = pending.len();

        for seg in pending {
            let client = client.clone();
            let urls = Arc::new({
                let mut v = vec![url.clone()];
                let mirrors = { rt.task.lock().mirrors.clone() };
                v.extend(mirrors);
                v
            });
            let mirror_start = seg.index % urls.len();
            let file = file.clone();
            let limiter = task_limiter.clone();
            let global = self.global_limiter.clone();
            let tx = tx.clone();
            let (referer, cred_origin, cookie, basic, headers) = {
                let t = rt.task.lock();
                let basic = match (t.username.as_deref(), t.password.as_deref()) {
                    (Some(u), Some(p)) if !u.is_empty() => Some((u.to_string(), p.to_string())),
                    _ => None,
                };
                let origin = if t.auth_origin.is_empty() {
                    t.url.clone()
                } else {
                    t.auth_origin.clone()
                };
                (
                    t.referer.clone(),
                    origin,
                    t.cookie.clone(),
                    basic,
                    t.headers.clone(),
                )
            };
            // ETag / Last-Modified 也用任务当前值：verify_remote 可能刚换过实体
            let (etag, last_modified) = {
                let t = rt.task.lock();
                (t.etag.clone(), t.last_modified.clone())
            };
            let cancel2 = cancel.clone();
            let seg_ua = task_ua.clone();
            set.spawn(async move {
                download_segment(
                    SegmentJob {
                        client,
                        urls,
                        mirror_start,
                        index: seg.index,
                        cursor: seg.cursor(),
                        end: seg.end,
                        total,
                        file,
                        limiter,
                        global,
                        tx,
                        etag,
                        last_modified,
                        referer,
                        cred_origin,
                        cookie,
                        basic,
                        headers,
                        ua: seg_ua,
                    },
                    cancel2,
                )
                .await
            });
        }
        drop(tx);

        let mut cancelled = false;
        // 周期性 checkpoint 的计时起点（见下面 select 里的 sync 分支）
        let mut last_sync = std::time::Instant::now();
        // 在跑的刷盘任务。用 Option 持有，避免慢盘上刷盘排队堆积。
        type SyncHandle = tokio::task::JoinHandle<std::io::Result<()>>;
        let mut sync_task: Option<SyncHandle> = None;
        // 自上次刷盘以来累计落盘的字节数：为 0 就不必刷（省掉空刷的 IO）
        let mut dirty: u64 = 0;
        if seg_count == 0 {
            // 没有待下载分片，直接完成
        } else {
            loop {
                tokio::select! {
                    // 周期性 checkpoint：把已写入的字节真正刷到磁盘。
                    //
                    // 任务 JSON 每 2s 落盘一次（tick 的 persist_due），但字节可能还躺在
                    // 页缓存里。进程崩溃不会丢页缓存（归 OS 管），断电/蓝屏会——真丢的时候，
                    // 重启会按 JSON 跳过「声称写完、其实没落盘」的区间，得到一个长度对、
                    // 内容错的文件。这里每 2s sync_data，把那个窗口收敛到 2s。
                    // 预分配让文件长度失去参考意义（恒等于 total），所以不能靠「文件多长」
                    // 反推进度，只能靠「刷过盘才敢认」。
                    //
                    // 但 `sync_data()` 是**同步阻塞**调用（Windows 上是 FlushFileBuffers），
                    // 慢盘上一次可能要几百毫秒到数秒。以前直接在 async 任务里调，会把
                    // tokio worker 线程整个占住：8 个分片的网络读取同时停摆、mpsc 也不消账，
                    // 表现就是「越下越慢，暂停再继续又飞快几秒，然后继续慢」。
                    // 现在一律丢进阻塞线程池，且上一轮没跑完就不再排队（慢盘不叠加刷盘风暴）。
                    _ = tokio::time::sleep_until(
                        tokio::time::Instant::from(
                            last_sync + std::time::Duration::from_secs(2)
                        )
                    ) => {
                        last_sync = std::time::Instant::now();
                        // 上一轮刷盘跑完才收账（handle 已完成，await 立即返回）
                        if sync_task.as_ref().is_some_and(|h| h.is_finished()) {
                            if let Some(h) = sync_task.take() {
                                if let Ok(Err(e)) = h.await {
                                    log::warn!("[checkpoint] .part 刷盘失败：{e}");
                                }
                            }
                        }
                        // 没有新字节就不用刷；上一轮还没刷完也不排队
                        if dirty > 0 && sync_task.is_none() {
                            let bytes = dirty;
                            dirty = 0;
                            let f = file.clone();
                            let t0 = std::time::Instant::now();
                            sync_task = Some(tokio::task::spawn_blocking(move || {
                                let r = f.sync_data();
                                // 慢盘排查用：刷盘耗时突然变长，就是「越下越慢」的元凶。
                                // 只记 debug，正常使用时不会刷屏。
                                log::debug!(
                                    "[checkpoint] 刷盘 {bytes} 字节耗时 {:?}",
                                    t0.elapsed()
                                );
                                r
                            }));
                        }
                    }
                    _ = cancel.cancelled() => {
                        cancelled = true;
                        set.abort_all();
                        break;
                    }
                    msg = rx.recv() => {
                        match msg {
                            Some((idx, n)) => {
                                {
                                    let mut t = rt.task.lock();
                                    if let Some(seg) = t.segments.iter_mut().find(|s| s.index == idx) {
                                        seg.done = (seg.done + n).min(seg.len());
                                    }
                                }
                                rt.downloaded.fetch_add(n, Ordering::Relaxed);
                                dirty += n;
                            }
                            // 所有分片都发完数据或出错（tx 已全部 drop）→ 退出
                            None => break,
                        }
                    }
                }
            }
        }
        // 兜底：通道关闭后仍需等 JoinSet 收尾（已在下方 join_next 处理）

        let mut first_err: Option<anyhow::Error> = None;
        while let Some(res) = set.join_next().await {
            match res {
                Ok(Err(e)) => {
                    if first_err.is_none() {
                        first_err = Some(e);
                    }
                }
                Err(e) if !e.is_cancelled() && first_err.is_none() => {
                    first_err = Some(anyhow!("下载线程异常: {e}"));
                }
                _ => {}
            }
        }

        if rt.is_current(generation) {
            *rt.running.lock() = false;
        }

        // 取消判定必须以令牌为准，不能只看 `cancelled` 标志：
        // `select!` 的两个分支可能同时就绪，取消时各分片迅速收工、通道随即关闭，
        // 若先命中 `rx.recv() == None` 分支，cancelled 仍是 false，
        // 半截文件就会被当成下载完成（数据丢失，进度还会被改写成总长度）。
        if cancelled || cancel.is_cancelled() {
            self.save_paused(&rt, generation);
            return Ok(());
        }

        if let Some(e) = first_err {
            // 分片出错：若已有进度，保留为错误态以便重试续传。
            // 过期 worker 的失败不能覆盖用户刚点的暂停 / 新一轮运行。
            self.fail_task(id, Some(generation), &e);
            return Ok(());
        }

        // 兜底：所有分片都真的写满才允许标记完成。
        // 通道提前关闭但既没取消也没错误时，宁可回落暂停保留断点。
        let unfinished = {
            let t = rt.task.lock();
            t.segments.iter().filter(|s| !s.is_done()).count()
        };
        if unfinished > 0 {
            self.save_paused(&rt, generation);
            return Ok(());
        }

        // 收尾：最后一批字节真正落盘后，才允许把 `.part` 改名成成品。
        // 同样走阻塞线程池——慢盘上这里可能要等一会儿，但不占 tokio worker。
        if let Some(h) = sync_task.take() {
            let _ = h.await;
        }
        if dirty > 0 {
            let f = file.clone();
            let _ = tokio::task::spawn_blocking(move || f.sync_data()).await;
        }

        self.finish_task(&rt, generation)?;
        Ok(())
    }

    /// 无 Range 支持 / 大小未知时的单流下载
    /// 返回 true = 正常完成；false = 用户取消（断点已保存）
    async fn run_stream_single(
        self: &Arc<Self>,
        rt: &Arc<Runtime>,
        generation: u64,
        cancel: &CancellationToken,
    ) -> Result<bool> {
        let (url, save_path, referer, task_snapshot) = {
            let t = rt.task.lock();
            (
                t.url.clone(),
                t.save_path.clone(),
                t.referer.clone(),
                t.clone(),
            )
        };
        let ua = task_snapshot
            .user_agent
            .clone()
            .unwrap_or_else(|| self.settings.read().user_agent.clone());
        // Referer is attached per hop below, never as a client default.
        let client = self.client_without_redirects(None, &ua)?;
        // 断点可信性：文件被删 / 截短 / 替换后不能按旧偏移发 Range，只能从头来
        let work_path = util::part_path(std::path::Path::new(&save_path));
        migrate_legacy_part(std::path::Path::new(&save_path), &work_path);
        let start = if self.verify_resume(rt, &work_path) {
            rt.downloaded.load(Ordering::Relaxed)
        } else {
            0
        };
        let mut headers = reqwest::header::HeaderMap::new();
        if start > 0 {
            headers.insert(
                RANGE,
                reqwest::header::HeaderValue::from_str(&format!("bytes={start}-"))?,
            );
            // 续传时把验证器一起发：服务器实体变了应回 200（整下），
            // 而不是按旧偏移给 206 —— 后者只能靠 check_partial_content 事后拦
            let validator = {
                let t = rt.task.lock();
                t.etag
                    .clone()
                    .map(|e| format!("\"{e}\""))
                    .or_else(|| t.last_modified.clone().filter(|s| !s.is_empty()))
            };
            if let Some(v) = validator {
                headers.insert(
                    reqwest::header::IF_RANGE,
                    reqwest::header::HeaderValue::from_str(&v)?,
                );
            }
        }
        if let Some(r) = referer {
            headers.insert(REFERER, reqwest::header::HeaderValue::from_str(&r)?);
        }
        // Range/If-Range are explicitly retained while credentials are recalculated per hop.
        let creds = Creds::from_task(&task_snapshot);
        let resp = send_with_credentials(
            &client,
            reqwest::Method::GET,
            &url,
            headers,
            creds,
            "请求失败",
        )
        .await?;
        let status = resp.status();
        // 请求了 Range 但服务器回 200（不支持续传）：必须从头写，否则文件会错位
        let resumed_by_server = status == StatusCode::PARTIAL_CONTENT;
        if resumed_by_server {
            // 206 必须正是请求的那个起点，且总长度与探测结果一致，
            // 否则说明服务器给了别的区间，按旧偏移落盘会写出错位数据
            let (expected_total, expected_etag, expected_lm) = {
                let t = rt.task.lock();
                (t.size, t.etag.clone(), t.last_modified.clone())
            };
            check_partial_content(
                &resp,
                start,
                None,
                expected_total,
                expected_etag.as_deref(),
                expected_lm.as_deref(),
            )?;
        } else if !status.is_success() {
            bail!("服务器返回 {}", status.as_u16());
        }
        let mut offset = if start > 0 && resumed_by_server {
            start
        } else {
            0
        };

        let file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(&work_path)?;
        {
            let mut t = rt.task.lock();
            t.resume_anchor = util::file_anchor(&work_path);
        }

        let mut stream = resp.bytes_stream();
        // 服务器不支持续传时，从头覆盖
        if offset == 0 && start > 0 {
            file.set_len(0)?;
        }

        loop {
            tokio::select! {
                _ = cancel.cancelled() => {
                    rt.downloaded.store(offset, Ordering::Relaxed);
                    self.save_paused(rt, generation);
                    return Ok(false);
                }
                // 与分片路径同一套空闲看门狗：单流任务同样会遇到「连接还在但不吐数据」
                idle = tokio::time::timeout(READ_IDLE_TIMEOUT, stream.next()) => {
                    let chunk = match idle {
                        Ok(c) => c,
                        Err(_) => {
                            return Err(FellError::new(
                                crate::error::ErrorKind::Network,
                                format!(
                                    "连接 {} 秒没有收到任何数据（判定为死连接）",
                                    READ_IDLE_TIMEOUT.as_secs()
                                ),
                            )
                            .into());
                        }
                    };
                    match chunk {
                        Some(Ok(bytes)) => {
                            let n = bytes.len() as u64;
                            // 取消安全：暂停时不再卡在限速 sleep 里
                            if !self.global_limiter.acquire_cancellable(n, cancel).await {
                                rt.downloaded.store(offset, Ordering::Relaxed);
                                self.save_paused(rt, generation);
                                return Ok(false);
                            }
                            write_at(&file, &bytes, offset)?;
                            offset += n;
                            rt.downloaded.store(offset, Ordering::Relaxed);
                        }
                        Some(Err(e)) => return Err(anyhow!("传输中断: {e}")),
                        None => break,
                    }
                }
            }
        }
        // 取消与流结束可能同时发生：以令牌为准，绝不能把半截文件当完成
        if cancel.is_cancelled() {
            rt.downloaded.store(offset, Ordering::Relaxed);
            self.save_paused(rt, generation);
            return Ok(false);
        }
        // 已知总长度时，字节数对不上同样不能算完成（连接可能被中途关闭）
        let expected = { rt.task.lock().size };
        if let Some(total) = expected {
            if offset < total {
                rt.downloaded.store(offset, Ordering::Relaxed);
                self.save_paused(rt, generation);
                return Ok(false);
            }
        }
        // 单流完成后补上 size
        {
            let mut t = rt.task.lock();
            if t.size.is_none() {
                t.size = Some(offset);
            }
            t.downloaded = offset;
        }
        Ok(true)
    }

    pub(crate) fn finish_task(&self, rt: &Arc<Runtime>, generation: u64) -> Result<()> {
        // 过期 worker（已被恢复 / 取消 / 删除）不得提交：
        // 否则它会把新一轮正在写的 `.part` 改名，或者把暂停的任务标成已完成。
        if !rt.is_current(generation) {
            return Ok(());
        }
        // 先落地再改状态：rename 失败（磁盘满/权限/被杀软占用）时任务必须是 Error，
        // 不能出现「状态 Completed 但文件还叫 xxx.part」这种自相矛盾的结果。
        {
            let (path, kind) = {
                let t = rt.task.lock();
                (t.save_path.clone(), t.kind)
            };
            // BT 的文件由 rqbit 自己管理（多文件/DHT 目录），不参与单文件 rename
            if kind != TaskKind::Bt {
                commit_part(Path::new(&path))
                    .with_context(|| format!("保存下载文件失败: {path}"))?;
            }
        }
        let dl = rt.downloaded.load(Ordering::Relaxed);
        // 任务已经成功，任何待重试排期都作废（否则表会随着成功任务慢慢漏）
        let tid = rt.task.lock().id.clone();
        self.retries.lock().clear(&tid);
        let mut reschedule = false;
        let completed = self.commit_state(rt, generation, TaskState::Completed, |t| {
            let total = t.size.unwrap_or(dl);
            // 确保分片状态与总量一致
            let sum: u64 = t.segments.iter().map(|s| s.done.min(s.len())).sum();
            t.downloaded = if t.segments.is_empty() {
                dl
            } else {
                sum.max(total)
            };
            if !t.segments.is_empty() {
                t.downloaded = total;
            }
            t.completed_at = Some(now_ms());
            t.speed = 0;
            t.clear_error();
            reschedule = t.interval_secs > 0;
        });
        if rt.is_current(generation) {
            *rt.running.lock() = false;
        }
        if !completed {
            return Ok(());
        }
        {
            // 只取一次锁：completed_at 与 created_at 必须在同一份快照上算
            let t = rt.task.lock();
            let secs = match (t.completed_at, t.created_at) {
                (Some(at), created) => (at - created).max(0) / 1000,
                _ => 0,
            };
            log::info!("[task] {tid} 完成，{dl} 字节，用时 {secs} 秒");
        }

        // 周期性同步：完成后按间隔重新调度（保持文件始终最新）
        if reschedule {
            let now = now_ms();
            let next_at = now + rt.task.lock().interval_secs as i64 * 1000;
            self.commit_state(rt, generation, TaskState::Scheduled, |t| {
                t.scheduled_at = Some(next_at);
                // 清零进度等待下一轮；**保留已下载文件**，到点后按 ETag/大小
                // 重新校验，内容未变化则无需重下（避免同步期间文件消失）
                t.downloaded = 0;
                t.segments.clear();
                t.completed_at = Some(now);
            });
            // 重新进到期堆，否则下一轮永远不会被触发（堆里是派生索引，不会自动更新）
            self.note_schedule(&rt.task.lock().id, next_at);
            rt.downloaded.store(0, Ordering::Relaxed);
        } else {
            // 全部任务都完成 → 触发「下载后动作」（关机 / 睡眠）
            self.maybe_after_complete();
        }
        Ok(())
    }

    /// 所有任务都处于终态时，按设置触发系统动作
    fn maybe_after_complete(&self) {
        let action = self.settings.read().after_complete.clone();
        if action != "shutdown" && action != "sleep" {
            return;
        }
        let all_done = {
            let map = self.tasks.lock();
            !map.is_empty()
                && map.values().all(|r| {
                    let t = r.task.lock();
                    t.state.is_terminal()
                })
        };
        if all_done {
            self.emit(EngineEvent::SystemAction(action));
            self.emit(EngineEvent::Notice(
                "全部下载完成，即将执行关机/睡眠动作".into(),
            ));
        }
    }

    // ───────────────────────── 后台循环 ─────────────────────────

    /// 启动定时器：进度上报、速度计算、定时任务触发、并发泵
    pub fn spawn_background(self: &Arc<Self>) {
        let me = self.clone();
        tokio::spawn(async move {
            let mut last: HashMap<TaskId, (u64, std::time::Instant)> = HashMap::new();
            let mut last_persist = std::time::Instant::now();
            loop {
                // 闲着就别空转：有活 500ms 一轮；只剩定时任务就睡到最近到期点；
                // 完全空闲时挂起等 `wake`（新增任务 / 恢复 / 网络变化都会叫醒）。
                let wait = me.next_tick_delay();
                tokio::select! {
                    _ = tokio::time::sleep(wait) => {}
                    _ = me.wake.notified() => {}
                }
                // 进程重启后 BT 会话是空的：先把持久化任务重新挂回去，再轮询状态
                me.bt_restore_pending().await;
                me.bt_update_all();

                let now = std::time::Instant::now();
                let persist_due = last_persist.elapsed().as_secs() >= 2;
                if persist_due {
                    last_persist = now;
                }

                // 只遍历活跃索引（排队/探测/下载/暂停/定时），
                // 已完成 / 出错的历史任务再多也不参与这一轮的任何工作。
                let targets = me.pick_tick_targets(&last);
                let running_cnt = targets.running.len();
                // 首次出现（或从终态回到活跃）的任务，广播一次当前快照，保证 UI 不错过
                for (id, rt) in targets.fresh {
                    let mut t = rt.task.lock();
                    t.speed = 0;
                    t.downloaded = rt.downloaded.load(Ordering::Relaxed);
                    t.rev = rt.bump_rev();
                    let snap = t.clone();
                    drop(t);
                    last.insert(id, (snap.downloaded, now));
                    me.emit(EngineEvent::TaskUpdated(snap));
                }
                for (id, rt, dl) in targets.running {
                    let progress = {
                        let mut t = rt.task.lock();
                        let prev_dl = t.downloaded;
                        let prev_speed = t.speed;
                        t.downloaded = dl;
                        if let Some((pdl, pt)) = last.get(&id).copied() {
                            let dt = now.duration_since(pt).as_secs_f64();
                            if dt > 0.05 {
                                // 瞬时速度抖动很大：分片进度是一批一批到的（每片 256 KiB），
                                // 再加上 tick 本身有几十毫秒漂移，直接把一次采样当速度会看到
                                // 「30 → 4 → 28 MB/s」这种锯齿——用户就是在这样的读数里
                                // 断定「下载变慢了」。这里做指数平滑，读数跟得上趋势、不再乱跳。
                                let inst = dl.saturating_sub(pdl) as f64 / dt;
                                t.speed = if prev_speed == 0 {
                                    inst as u64
                                } else {
                                    (prev_speed as f64 * 0.6 + inst * 0.4) as u64
                                };
                            }
                        }
                        t.rev = rt.bump_rev();
                        // 关键：取快照与入队必须在**同一把任务锁内**完成。
                        // 否则 pause() 恰好在两者之间把状态改成 Paused 并落盘，
                        // 这条带着 Downloading 的旧快照随后写入，会把暂停覆盖回下载中。
                        if persist_due && t.state == TaskState::Downloading {
                            // checkpoint 标记与 JSON 同一次写入：两者要么一起落盘、要么都没写
                            t.checkpoint_at = Some(now_ms());
                            me.store.enqueue_save_owned(t.clone());
                        }
                        if Self::progress_is_redundant(prev_dl, prev_speed, dl) {
                            None
                        } else {
                            Some(t.progress_snapshot())
                        }
                    };
                    last.insert(id, (dl, now));
                    // 进度只发增量字段，静态信息（URL/镜像/凭据）不再重复传输
                    if let Some(progress) = progress {
                        me.emit(EngineEvent::TaskProgress(Box::new(progress)));
                    }
                }

                // 清理已离开活跃集合（完成/出错/删除）的进度基准
                {
                    let live = me.live.lock();
                    last.retain(|k, _| live.contains(k));
                }

                // 定时任务触发
                for id in targets.due {
                    if let Err(e) = me.resume(&id).await {
                        log::warn!("[sched] 定时启动 {id} 失败：{e:#}");
                    }
                    // 兜底：`take_due_scheduled` 已经把这条从堆里 pop 掉了。
                    // 如果 resume 没能把任务推离 Scheduled（异常分支），它既不在堆里、
                    // `scheduled_at` 又已经过去，就再也不会被触发——定时任务静默失踪。
                    me.requeue_if_still_scheduled(&id, 5_000);
                }

                // 平台说没网，但有任务在等重试：别全信它，自己连一次目标端口。
                // 这里只连 TCP、不碰任务状态——直接重试会在界面留下「Error ↔ 下载中」
                // 的闪烁（断网时每轮探测都闪一次），用户会以为程序在乱动。
                if !me.network_available() && me.retry_waiting() > 0 && me.should_self_probe() {
                    // 先把 id 列表拷出来再 await：循环里直接持有 MutexGuard 会跨 await 死锁
                    let waiting = me.retries.lock().waiting();
                    for id in waiting {
                        let Some((host, port)) = me.task_endpoint(&id) else {
                            continue;
                        };
                        if tcp_reachable(&host, port).await {
                            log::info!("[net] 自检可达 {host}:{port}，判定网络已恢复");
                            me.set_network_available(true);
                            break;
                        }
                    }
                }

                // 自动重试：只处理「错误态 + 到点」的任务。
                //
                // 断网期间不触发（否则退避几轮就把 5 次预算全烧光，用户把网络打开时
                // 早已放弃）；网络恢复的瞬间 set_network_available(true) 会把排期提前到现在。
                // 上面那段自检保证「平台一直说没网但其实有网」也能自己走出来。
                if me.network_available() {
                    let now = std::time::Instant::now();
                    let due = me.retries.lock().due(now);
                    for id in due {
                        // 排期可能与真实状态脱钩（用户暂停/删了、或者别的路径重开过），
                        // 只有仍处于错误态才继续，否则把这条排期清掉
                        let state = me.get(&id).map(|t| t.state);
                        if state == Some(TaskState::Error) {
                            me.retries.lock().fired(&id);
                            // 注意走 resume_impl 而不是 resume：
                            // 后者会清空重试预算，自动重试就永远不会到上限
                            let _ = me.resume_impl(&id).await;
                            // 兜底：resume_impl 可能早退（并发泵已经拉起 / 文件被占用），
                            // 既没开始传输也没走到 fail_task。此时排期停在 due=None，
                            // 谁都不会再触发它，任务就会「承诺稍后重试」却永远不动。
                            if me.get(&id).map(|t| t.state) == Some(TaskState::Error) {
                                let rearmed = me.retries.lock().rearm(&id, now);
                                if rearmed {
                                    log::warn!(
                                        "[retry] {id} 未能重启，{}s 后再试",
                                        crate::retry::REARM_SECS
                                    );
                                }
                            }
                        } else {
                            me.retries.lock().clear(&id);
                        }
                    }
                }

                // 并发泵：把排队任务提起来
                let max = me.settings.read().max_concurrent_tasks.max(1);
                if running_cnt < max {
                    for id in targets.queued.into_iter().take(max - running_cnt) {
                        let _ = me.resume(&id).await;
                    }
                }
            }
        });
    }

    /// 这条进度事件是否「不携带任何新信息」。
    ///
    /// 字节没推进、且上一条事件已经把速度归零：UI 收到的内容与上一条逐字节相同。
    /// 连接卡住、被限速到 0、等重试时这个状态会持续很久，继续每 500ms 发一次，
    /// 只是让 IPC 序列化 + webview 反序列化同一份 JSON。
    ///
    /// 速度归零的那一次**必须**发（`prev_speed != 0`），否则界面会一直停在
    /// 停滞前的高速度上。落盘不受影响：`enqueue_save_owned` 在判断之前就执行了。
    fn progress_is_redundant(prev_downloaded: u64, prev_speed: u64, now_downloaded: u64) -> bool {
        now_downloaded == prev_downloaded && prev_speed == 0
    }

    /// tick 的选取阶段：从活跃索引挑出本轮要处理的任务。
    ///
    /// 关键点：这里**只**遍历 `live`（非终态任务），不再扫全表。
    /// 已完成/出错的历史任务可能上万条，以前每 500ms 都要遍历一遍并逐个加锁，
    /// 历史越多后台 CPU 越高；现在开销只与活跃任务数相关。
    ///
    /// `examined` 是实际检查过的任务数，测试用它守住「不退回全表扫描」。
    fn pick_tick_targets(&self, last: &HashMap<TaskId, (u64, std::time::Instant)>) -> TickTargets {
        // 先克隆 id 再拿表：两把锁只短暂嵌套，且顺序固定为 live → tasks
        let ids: Vec<TaskId> = self.live.lock().iter().cloned().collect();
        // 到期任务走堆，不再逐任务比对 `scheduled_at`（1000 个定时任务也不产生 1000 次加锁）
        let due = self.take_due_scheduled(now_ms());
        let map = self.tasks.lock();
        let mut out = TickTargets {
            examined: ids.len(),
            due,
            ..Default::default()
        };
        for id in ids {
            // 任务刚被删除、索引还没同步：跳过即可（索引是派生数据，不是事实来源）
            let Some(rt) = map.get(&id) else { continue };
            let running = *rt.running.lock();
            let state = rt.task.lock().state;
            if running {
                out.running
                    .push((id, rt.clone(), rt.downloaded.load(Ordering::Relaxed)));
                continue;
            }
            // 跑过的任务每轮都会进 last，所以这里只会命中「首次出现 / 重新活跃」
            if !last.contains_key(&id) {
                out.fresh.push((id.clone(), rt.clone()));
            }
            if state == TaskState::Queued {
                out.queued.push(id);
            }
        }
        out
    }
}

/// 一轮 tick 需要处理的任务集合（全部来自活跃索引）。
#[derive(Default)]
struct TickTargets {
    /// 正在运行：广播进度、算速度、周期落盘
    running: Vec<(TaskId, Arc<Runtime>, u64)>,
    /// 本轮需要补发一次完整快照的任务
    fresh: Vec<(TaskId, Arc<Runtime>)>,
    /// 到点该启动的定时任务
    due: Vec<TaskId>,
    /// 排队等待并发槽的任务
    queued: Vec<TaskId>,
    /// 本轮实际检查的任务数（只应随活跃任务数增长）
    #[cfg_attr(not(test), allow(dead_code))]
    examined: usize,
}

trait IfEmpty {
    fn if_empty_then(self, fallback: String) -> String;
}
impl IfEmpty for String {
    fn if_empty_then(self, fallback: String) -> String {
        if self.trim().is_empty() {
            fallback
        } else {
            self
        }
    }
}

/// 分片规划：按连接数切分；连接数不能超过剩余字节数
pub fn plan_segments(total: Option<u64>, supports_range: bool, conns: usize) -> Vec<Segment> {
    let Some(total) = total else {
        return vec![];
    };
    if total == 0 {
        return vec![];
    }
    if !supports_range {
        return vec![Segment {
            index: 0,
            start: 0,
            end: total - 1,
            done: 0,
        }];
    }
    // 每段至少 1MB，避免过多连接
    let min_seg = 1024 * 1024u64;
    let max_by_size = (total / min_seg).max(1) as usize;
    let n = conns.clamp(1, 64).min(max_by_size);
    let base = total / n as u64;
    let rem = total % n as u64;
    let mut out = Vec::with_capacity(n);
    let mut start = 0u64;
    for i in 0..n {
        let mut len = base;
        if (i as u64) < rem {
            len += 1;
        }
        if len == 0 {
            continue;
        }
        out.push(Segment {
            index: out.len(),
            start,
            end: start + len - 1,
            done: 0,
        });
        start += len;
    }
    out
}

struct SegmentJob {
    client: Client,
    /// 主地址 + 镜像池（轮转分配实现多源并行）
    urls: Arc<Vec<String>>,
    /// 本分片起始使用的镜像下标（= 分片序号对镜像数取模）
    mirror_start: usize,
    index: usize,
    cursor: u64,
    end: u64,
    /// 探测得到的总长度（未知为 None），用于核对 Content-Range 的 /total
    total: Option<u64>,
    file: Arc<File>,
    limiter: Arc<RateLimiter>,
    global: Arc<RateLimiter>,
    tx: tokio::sync::mpsc::Sender<(usize, u64)>,
    etag: Option<String>,
    /// 服务器没给 ETag 时的续传验证器（If-Range 与 206 比对都用它）
    last_modified: Option<String>,
    referer: Option<String>,
    /// 认证归属 origin：镜像地址与它不一致时不发送 cookie / basic
    cred_origin: String,
    cookie: Option<String>,
    basic: Option<(String, String)>,
    headers: HashMap<String, String>,
    ua: Option<String>,
}

/// 删除下载产物：分片下载直接写目标文件，未完成的也是同一个路径；
/// Windows 上文件句柄可能还没释放，所以带几次退避重试。
///
/// 安全边界：只删除“单个文件”。绝不对目录做递归删除——BT 的顶层名称可能
/// 与用户原有同名目录重合，`remove_dir_all` 会越出任务自有产物范围。
/// 把 `<最终名>.part` 落地为最终文件名。
///
/// 同盘 rename 是原子的：目录里要么是旧的完整文件，要么是新的完整文件，
/// 不会出现「一半新一半旧」。目标可能还留着建任务时预占的 0 字节占位文件，
/// Windows 下 std 的 rename 走 MoveFileExW(MOVEFILE_REPLACE_EXISTING)，可覆盖。
fn commit_part(final_path: &Path) -> Result<()> {
    let part = util::part_path(final_path);
    if !part.exists() {
        // 没有 .part：可能是重复调用（周期同步/已提交过），或协议自己写了最终文件
        return Ok(());
    }
    std::fs::rename(&part, final_path).map_err(|e| {
        FellError::from(e).context(format!(
            "无法把 {} 重命名为 {}",
            part.display(),
            final_path.display()
        ))
    })?;
    Ok(())
}

/// 老版本直接往最终文件名里写：升级后首次续传时把已有的部分数据搬到 `.part`，
/// 避免把用户已经下了一半的进度当垃圾丢掉。
fn migrate_legacy_part(final_path: &Path, part: &Path) {
    if part.exists() || final_path == part {
        return;
    }
    let Ok(meta) = std::fs::metadata(final_path) else {
        return;
    };
    if !meta.is_file() || meta.len() == 0 {
        return;
    }
    if let Err(e) = std::fs::rename(final_path, part) {
        log::warn!("[migrate] 无法把旧的部分文件搬到 .part（将从头重下）: {e}");
    }
}

/// 删除任务产物：调用方传进来的路径已经过 `PathRegistry` 校验。
///
/// 不递归删目录：目录可能和用户原有的同名目录重合，删它是越界行为；
/// 目录类产物由协议自己的受控清单（BT）处理。
async fn remove_files(files: &[std::path::PathBuf]) {
    for f in files {
        remove_one(f).await;
    }
}

async fn remove_one(path: &std::path::Path) {
    let path = path.to_string_lossy().to_string();
    if path.trim().is_empty() {
        return;
    }
    for i in 0..8u64 {
        match std::fs::symlink_metadata(&path) {
            Ok(meta) if meta.is_dir() => {
                // 目录不是本函数的删除对象：交给协议自己的受控清单处理
                log::warn!("[delete] 跳过目录（不做递归删除）: {path}");
                return;
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
            Err(_) => {
                tokio::time::sleep(std::time::Duration::from_millis(60 * (i + 1))).await;
                continue;
            }
        }
        match std::fs::remove_file(&path) {
            Ok(()) => return,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
            Err(_) => tokio::time::sleep(std::time::Duration::from_millis(60 * (i + 1))).await,
        }
    }
    log::warn!("[delete] 文件删除失败（已重试）: {path}");
}

/// 比对「续传前记录的验证器」与「本次 206 响应带的验证器」。
///
/// 规则（保守优先）：
/// * 有强 ETag 时以 ETag 为准，原样字符串比较（弱 ETag `W/"x"` 不等于 `"x"`：
///   RFC 7233 规定 If-Range 只能用强验证器，把弱标签当成相同可能拼出新旧字节）；
/// * 没有 ETag 但有 Last-Modified 时，用 Last-Modified 兜底；
/// * 响应里两个都没给：无法判断，放行（很多 CDN 不回 ETag，直接拒绝会误伤）；
/// * 期望值为空：等价于「没有可比的验证器」，放行。
fn check_validators(
    expected_etag: Option<&str>,
    expected_lm: Option<&str>,
    got_etag: Option<&str>,
    got_lm: Option<&str>,
) -> Result<()> {
    let want_etag = expected_etag.map(str::trim).filter(|s| !s.is_empty());
    if let Some(want) = want_etag {
        let got = got_etag.map(|v| v.trim().trim_matches('"')).unwrap_or("");
        if !got.is_empty() && got != want.trim_matches('"') {
            return Err(FellError::new(
                crate::error::ErrorKind::Integrity,
                format!("远端文件已变化（ETag 期望 {want:?}，实际 {got:?}），不能续传"),
            )
            .into());
        }
        return Ok(());
    }
    let want_lm = expected_lm.map(str::trim).filter(|s| !s.is_empty());
    if let (Some(want), Some(got)) = (want_lm, got_lm.map(str::trim).filter(|s| !s.is_empty())) {
        if got != want {
            return Err(FellError::new(
                crate::error::ErrorKind::Integrity,
                format!("远端文件已变化（Last-Modified 期望 {want}，实际 {got}），不能续传"),
            )
            .into());
        }
    }
    Ok(())
}

/// 校验 206 响应的 `Content-Range` 是否与本次请求严格对应。
///
/// 只信状态码是危险的：起点被换成 0、区间被截短、总长度变了都仍可能返回 206，
/// 数据会被写进错误偏移，最后得到一个长度对、内容乱的成品。这里逐项核对
/// 起点 / 终点（不得越过请求区间）/ 总长度（若已知），任何一项不符都报错重试。
fn check_partial_content(
    resp: &reqwest::Response,
    expected_start: u64,
    expected_end: Option<u64>,
    expected_total: Option<u64>,
    expected_etag: Option<&str>,
    expected_last_modified: Option<&str>,
) -> Result<()> {
    // 有的服务器会忽略 If-Range 照旧回 206：区间看着对，实体却已经换了。
    // 这种情况只有比对验证器才能发现，否则会把新旧字节拼在一起。
    // 服务器只给 Last-Modified 时用时间戳兜底（没有 ETag 可比的常见情形）。
    check_validators(
        expected_etag,
        expected_last_modified,
        resp.headers().get(ETAG).and_then(|v| v.to_str().ok()),
        resp.headers()
            .get(LAST_MODIFIED)
            .and_then(|v| v.to_str().ok()),
    )?;
    let Some(cr) = resp
        .headers()
        .get(CONTENT_RANGE)
        .and_then(|v| v.to_str().ok())
    else {
        return Err(FellError::new(
            crate::error::ErrorKind::Integrity,
            "服务器返回 206 但缺少 Content-Range，无法确认数据区间",
        )
        .into());
    };
    let Some((start, end, total)) = util::parse_content_range(cr) else {
        return Err(FellError::new(
            crate::error::ErrorKind::Integrity,
            format!("Content-Range 无法解析: {cr}"),
        )
        .into());
    };
    if end < start {
        return Err(FellError::new(
            crate::error::ErrorKind::Integrity,
            format!("Content-Range 区间非法（{start}-{end}）"),
        )
        .into());
    }
    if start != expected_start {
        return Err(FellError::new(
            crate::error::ErrorKind::Integrity,
            format!("服务器返回的区间起点不符（期望 {expected_start}，实际 {start}）"),
        )
        .into());
    }
    if let Some(want_end) = expected_end {
        if end > want_end {
            return Err(FellError::new(
                crate::error::ErrorKind::Integrity,
                format!("服务器返回的区间超出请求（请求到 {want_end}，实际到 {end}）"),
            )
            .into());
        }
    }
    if let (Some(want), Some(got)) = (expected_total, total) {
        if want != got {
            return Err(FellError::new(
                crate::error::ErrorKind::Integrity,
                format!("服务器声明的总长度不一致（期望 {want}，实际 {got}）"),
            )
            .into());
        }
    }
    if let (Some(e), Some(t)) = (expected_end, total) {
        if t <= e {
            return Err(FellError::new(
                crate::error::ErrorKind::Integrity,
                format!("Content-Range 总长度 {t} 不足以覆盖请求终点 {e}"),
            )
            .into());
        }
    }
    Ok(())
}

async fn download_segment(job: SegmentJob, cancel: CancellationToken) -> Result<()> {
    // 关键：cursor 必须在重试之间保持，否则中断重连会从分片起点重新拉取，
    // 既浪费流量，又会让已下载计数重复累加（进度虚高 / 文件出现重复数据）。
    let mut cursor = job.cursor;
    let mut attempt = 0u32;
    loop {
        if cancel.is_cancelled() || cursor > job.end {
            return Ok(());
        }
        // 每次重试轮换镜像：不同分片起点不同 → 多镜像同时参与下载；
        // 某镜像挂了自动切到下一个。
        let mirror_idx = (job.mirror_start + attempt as usize) % job.urls.len().max(1);
        match fetch_segment(&job, &mut cursor, mirror_idx, &cancel).await {
            Ok(()) => return Ok(()),
            Err(e) => {
                attempt += 1;
                if attempt >= 6 || cancel.is_cancelled() {
                    return Err(e);
                }
                let msg = format!("{e:#}");
                // 429/503 是服务器主动限流，需要长退避；其余用短退避
                let backoff_ms = if msg.contains("429") || msg.contains("503") {
                    1200u64 * attempt as u64
                } else {
                    400u64 * attempt as u64
                };
                tokio::time::sleep(std::time::Duration::from_millis(backoff_ms)).await;
            }
        }
    }
}

/// 拉取本分片剩余部分。每成功写入一块就推进 `cursor`，失败时调用方可据此续拉。
async fn fetch_segment(
    job: &SegmentJob,
    cursor: &mut u64,
    mirror_idx: usize,
    cancel: &CancellationToken,
) -> Result<()> {
    let client = job.client.clone();
    let url = &job.urls[mirror_idx % job.urls.len()];
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert(
        RANGE,
        reqwest::header::HeaderValue::from_str(&format!("bytes={}-{}", *cursor, job.end))?,
    );
    let ua = job.ua.clone().unwrap_or_else(user_agent_hdr);
    headers.insert(USER_AGENT, reqwest::header::HeaderValue::from_str(&ua)?);
    // If-Range 只接受强验证器：有 ETag 用 ETag，没有就用 Last-Modified 原值
    if let Some(etag) = &job.etag {
        headers.insert(
            reqwest::header::IF_RANGE,
            reqwest::header::HeaderValue::from_str(&format!("\"{etag}\""))?,
        );
    } else if let Some(lm) = &job.last_modified {
        if !lm.is_empty() {
            headers.insert(
                reqwest::header::IF_RANGE,
                reqwest::header::HeaderValue::from_str(lm)?,
            );
        }
    }
    if let Some(r) = &job.referer {
        headers.insert(REFERER, reqwest::header::HeaderValue::from_str(r)?);
    }
    let creds = Creds::new(
        &job.cred_origin,
        job.cookie.as_deref(),
        job.basic.as_ref().map(|(u, p)| (u.as_str(), p.as_str())),
        &job.headers,
    );
    let resp = send_with_credentials(
        &client,
        reqwest::Method::GET,
        url,
        headers,
        creds,
        "分片请求失败",
    )
    .await?;
    let status = resp.status();

    if status == StatusCode::OK {
        // 服务器忽略了 Range（If-Range 校验失败或本身不支持）
        return Err(FellError::new(
            crate::error::ErrorKind::Unsupported,
            "服务器不支持分段（返回 200），请减少连接数后重试",
        )
        .into());
    }
    if status != StatusCode::PARTIAL_CONTENT {
        return Err(FellError::http(
            status.as_u16(),
            format!("分片请求失败: HTTP {}", status.as_u16()),
        )
        .into());
    }
    // 206 必须与请求区间严格对应，否则写入位置会错位
    check_partial_content(
        &resp,
        *cursor,
        Some(job.end),
        job.total,
        job.etag.as_deref(),
        job.last_modified.as_deref(),
    )?;

    let mut stream = resp.bytes_stream();
    // 写入聚合：本分片内部是严格顺序写的，没必要收到一块就落一次盘。
    // 攒到 WRITE_BATCH 再写：
    //  * 8 路并发时单次写入从 8–64 KiB 提到 256 KiB。机械盘 / 慢 SSD 对「同一文件
    //    8 个偏移交替小写」最敏感，典型表现正是「前几秒靠页缓存飞快，之后暴跌」；
    //  * 少掉大量 pwrite syscall 与 mpsc 往返。
    // 语义不变：`cursor` 依然只表示「已落盘的位置」，缓冲区里的字节不算进度。
    // 取消 / 出错时直接丢掉缓冲区，续传会从 cursor 重新拉这一段，不会留空洞。
    const WRITE_BATCH: usize = 256 * 1024;
    let mut pending: Vec<u8> = Vec::with_capacity(WRITE_BATCH);
    loop {
        tokio::select! {
            _ = cancel.cancelled() => return Ok(()),
            // 空闲看门狗：`select!` 的这支每轮重新计时的前提是「有数据就一直有 future 完成」，
            // 所以这里套一层 timeout 而不是包整个循环——只要还在收数据就永远不会触发。
            idle = tokio::time::timeout(READ_IDLE_TIMEOUT, stream.next()) => {
                let chunk = match idle {
                    Ok(c) => c,
                    Err(_) => {
                        return Err(FellError::new(
                            crate::error::ErrorKind::Network,
                            format!(
                                "连接 {} 秒没有收到任何数据（判定为死连接）",
                                READ_IDLE_TIMEOUT.as_secs()
                            ),
                        )
                        .into());
                    }
                };
                match chunk {
                    Some(Ok(bytes)) => {
                        // 服务器可能多给数据，按分片边界截断（剩余的算上缓冲区里还没落盘的）
                        let remain = job.end + 1 - (*cursor + pending.len() as u64);
                        let take = (bytes.len() as u64).min(remain) as usize;
                        if take == 0 {
                            return Ok(());
                        }
                        let part = &bytes[..take];
                        // 取消安全：暂停时退还预约，不留下「未来债务」阻塞其他任务
                        if !job.global.acquire_cancellable(part.len() as u64, cancel).await {
                            return Ok(());
                        }
                        if !job.limiter.acquire_cancellable(part.len() as u64, cancel).await {
                            return Ok(());
                        }
                        pending.extend_from_slice(part);
                        // 攒满一批、或已经够到分片末尾，就落盘
                        if pending.len() >= WRITE_BATCH || *cursor + pending.len() as u64 > job.end {
                            // 先写盘、再推进 cursor、最后才上报进度：
                            // 这三步之间被打断最多「少认进度」，绝不会出现「认了却没写」
                            write_at(&job.file, &pending, *cursor).map_err(FellError::from)?;
                            let n = pending.len() as u64;
                            *cursor += n;
                            pending.clear();
                            if job.tx.send((job.index, n)).await.is_err() {
                                // 接收端已关闭（取消/收工），正常退出
                                return Ok(());
                            }
                        }
                        if *cursor > job.end {
                            return Ok(());
                        }
                    }
                    Some(Err(e)) => {
                        return Err(FellError::from(e).context("读取数据失败").into());
                    }
                    None => {
                        return Err(FellError::new(
                            crate::error::ErrorKind::Network,
                            format!("连接提前结束（{}/{}）", *cursor, job.end + 1),
                        )
                        .into());
                    }
                }
            }
        }
    }
}

fn user_agent_hdr() -> String {
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36".into()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn custom_headers_reject_engine_controls_and_duplicate_names() {
        for name in [
            "Host",
            "Range",
            "If-Range",
            "If-Match",
            "Accept-Encoding",
            "Content-Length",
            "Connection",
        ] {
            assert!(
                validate_custom_headers(&HashMap::from([(name.into(), "x".into())])).is_err(),
                "accepted {name}"
            );
        }
        assert!(validate_custom_headers(&HashMap::from([
            ("X-Key".into(), "one".into()),
            ("x-key".into(), "two".into()),
        ]))
        .is_err());
        assert!(
            validate_custom_headers(&HashMap::from([("X-Key".into(), "one\r\ntwo".into())]))
                .is_err()
        );
        let headers =
            validate_custom_headers(&HashMap::from([("X-Key".into(), "secret".into())])).unwrap();
        assert_eq!(headers["x-key"], "secret");
    }

    /// 凭据只发给原始 origin：镜像、换端口、http/https 互换都收不到 Cookie/Basic。
    #[test]
    fn creds_only_sent_to_original_origin() {
        use reqwest::header::AUTHORIZATION;
        let client = Client::new();
        let headers = HashMap::from([("x-api-key".to_string(), "secret-key".to_string())]);
        let creds = Creds::new(
            "https://example.com/dir/file.zip",
            Some("sid=abc"),
            Some(("user", "pass")),
            &headers,
        );

        let build = |url: &str| {
            creds
                .apply(client.get(url), url)
                .build()
                .expect("请求应可构造")
        };

        // 同 origin（路径不同）→ 带凭据
        let same = build("https://example.com/other/path");
        assert_eq!(same.headers().get(COOKIE).unwrap(), "sid=abc");
        assert!(same.headers().get(AUTHORIZATION).is_some());
        assert_eq!(same.headers().get("x-api-key").unwrap(), "secret-key");

        // 不同 origin → 完全不带凭据
        for url in [
            "https://mirror.example/file.zip",
            "https://example.com:8443/file.zip",
            "http://example.com/file.zip",
            "https://cdn.example.com/file.zip",
        ] {
            let r = build(url);
            assert!(r.headers().get(COOKIE).is_none(), "{url} 不应收到 Cookie");
            assert!(
                r.headers().get(AUTHORIZATION).is_none(),
                "{url} 不应收到 Basic"
            );
            assert!(
                r.headers().get("x-api-key").is_none(),
                "{url} 不应收到自定义密钥"
            );
        }
    }

    #[tokio::test]
    async fn credential_redirect_hops_rebuild_headers_and_preserve_range() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        async fn serve_one(listener: TcpListener) -> String {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut raw = vec![0; 8192];
            let n = stream.read(&mut raw).await.unwrap();
            let request = String::from_utf8_lossy(&raw[..n]).to_string();
            assert!(
                request.starts_with("GET /final HTTP/1.1")
                    || request.starts_with("GET /hop HTTP/1.1"),
                "{request}"
            );
            assert!(
                request.to_ascii_lowercase().contains("range: bytes=4-9"),
                "{request}"
            );
            assert!(
                !request
                    .to_ascii_lowercase()
                    .contains("x-api-key: secret-key"),
                "Cross-port redirect must not carry custom credentials: {request}"
            );
            assert!(
                !request.to_ascii_lowercase().contains("referer:"),
                "Cross-port redirect must not carry Referer: {request}"
            );
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .await
                .unwrap();
            request
        }

        let first = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let first_port = first.local_addr().unwrap().port();
        let second = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let second_port = second.local_addr().unwrap().port();
        let first_task = tokio::spawn(async move {
            let (mut stream, _) = first.accept().await.unwrap();
            let mut raw = vec![0; 8192];
            let n = stream.read(&mut raw).await.unwrap();
            let request = String::from_utf8_lossy(&raw[..n]).to_string();
            assert!(
                request
                    .to_ascii_lowercase()
                    .contains("x-api-key: secret-key"),
                "{request}"
            );
            assert!(
                request.to_ascii_lowercase().contains("range: bytes=4-9"),
                "{request}"
            );
            let location = format!("Location: http://127.0.0.1:{second_port}/final\r\n");
            let response = format!(
                "HTTP/1.1 302 Found\r\n{location}Content-Length: 0\r\nConnection: close\r\n\r\n"
            );
            stream.write_all(response.as_bytes()).await.unwrap();
        });
        let second_task = tokio::spawn(serve_one(second));
        let client = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let headers = HashMap::from([("x-api-key".to_string(), "secret-key".to_string())]);
        let origin = format!("http://127.0.0.1:{first_port}/start");
        let creds = Creds::new(&origin, None, None, &headers);
        let mut request_headers = reqwest::header::HeaderMap::new();
        request_headers.insert(RANGE, "bytes=4-9".parse().unwrap());
        request_headers.insert(REFERER, "https://private.example/source".parse().unwrap());
        let response = send_with_credentials(
            &client,
            reqwest::Method::GET,
            &format!("http://127.0.0.1:{first_port}/hop"),
            request_headers,
            creds,
            "redirect test",
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        first_task.await.unwrap();
        second_task.await.unwrap();
    }

    #[tokio::test]
    async fn credential_redirect_same_origin_keeps_headers_and_resolves_relative_location() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            for (path, status) in [("/start", 302), ("/final", 200)] {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut raw = vec![0; 8192];
                let n = stream.read(&mut raw).await.unwrap();
                let request = String::from_utf8_lossy(&raw[..n]).to_string();
                assert!(
                    request.starts_with(&format!("GET {path} HTTP/1.1")),
                    "{request}"
                );
                assert!(
                    request
                        .to_ascii_lowercase()
                        .contains("x-api-key: secret-key"),
                    "{request}"
                );
                if status == 302 {
                    let response = "HTTP/1.1 302 Found\r\nLocation: /final\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                    stream.write_all(response.as_bytes()).await.unwrap();
                } else {
                    stream
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        )
                        .await
                        .unwrap();
                }
            }
        });
        let client = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let headers = HashMap::from([("x-api-key".to_string(), "secret-key".to_string())]);
        let origin = format!("http://127.0.0.1:{port}/start");
        let creds = Creds::new(&origin, None, None, &headers);
        let response = send_with_credentials(
            &client,
            reqwest::Method::GET,
            &origin,
            reqwest::header::HeaderMap::new(),
            creds,
            "same-origin redirect test",
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn credential_redirect_limit_is_enforced() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            for i in 0..=MAX_CREDENTIAL_REDIRECTS {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut raw = vec![0; 4096];
                let _ = stream.read(&mut raw).await.unwrap();
                let response = format!("HTTP/1.1 302 Found\r\nLocation: /{}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n", i + 1);
                stream.write_all(response.as_bytes()).await.unwrap();
            }
        });
        let client = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let headers = HashMap::new();
        let origin = format!("http://127.0.0.1:{port}/0");
        let creds = Creds::new(&origin, None, None, &headers);
        let result = send_with_credentials(
            &client,
            reqwest::Method::GET,
            &origin,
            reqwest::header::HeaderMap::new(),
            creds,
            "redirect loop test",
        )
        .await;
        assert!(result.is_err());
        server.await.unwrap();
    }

    /// 删除只允许作用于单个文件：目录（可能含用户原有内容）必须原样保留。
    #[tokio::test]
    async fn remove_files_skips_directories() {
        let root = std::env::temp_dir().join(format!("felldl-del-{}", uuid::Uuid::new_v4()));
        let keep_dir = root.join("pre-existing");
        std::fs::create_dir_all(&keep_dir).unwrap();
        let sentinel = keep_dir.join("keep.txt");
        std::fs::write(&sentinel, b"do not touch").unwrap();
        let file = root.join("payload.bin");
        std::fs::write(&file, b"data").unwrap();

        remove_files(std::slice::from_ref(&file)).await;
        assert!(!file.exists(), "普通文件应被删除");

        remove_files(std::slice::from_ref(&keep_dir)).await;
        assert!(sentinel.exists(), "目录及其内容不得被递归删除");

        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn plan_segments_full_coverage() {
        let segs = plan_segments(Some(10_000_000), true, 8);
        assert_eq!(segs.len(), 8);
        assert_eq!(segs[0].start, 0);
        assert_eq!(segs.last().unwrap().end, 9_999_999);
        for w in segs.windows(2) {
            assert_eq!(w[0].end + 1, w[1].start, "分片必须连续无缝");
        }
        let total: u64 = segs.iter().map(|s| s.len()).sum();
        assert_eq!(total, 10_000_000);
    }

    #[test]
    fn plan_segments_small_file_uses_one() {
        let segs = plan_segments(Some(1000), true, 16);
        assert_eq!(segs.len(), 1);
        assert_eq!(segs[0].end, 999);
    }

    #[test]
    fn plan_segments_no_range() {
        let segs = plan_segments(Some(5_000_000), false, 16);
        assert_eq!(segs.len(), 1);
        assert_eq!(segs[0].len(), 5_000_000);
    }

    #[test]
    fn plan_segments_zero_and_none() {
        assert!(plan_segments(Some(0), true, 8).is_empty());
        assert!(plan_segments(None, true, 8).is_empty());
    }

    #[test]
    fn segment_cursor_tracks_resume() {
        let mut s = Segment {
            index: 0,
            start: 100,
            end: 199,
            done: 40,
        };
        assert_eq!(s.cursor(), 140);
        assert!(!s.is_done());
        s.done = 100;
        assert!(s.is_done());
        assert_eq!(s.len(), 100);
    }

    // ───────────── 状态机 / 运行代号 ─────────────

    fn test_task(id: &str, state: TaskState) -> Task {
        serde_json::from_value(serde_json::json!({
            "id": id,
            "url": "https://example.com/f.bin",
            "file_name": "f.bin",
            "save_dir": "/tmp",
            "save_path": "/tmp/f.bin",
            "state": state,
        }))
        .expect("最小任务 JSON 应能反序列化")
    }

    /// 终态不能被「迟到」的写入打回去。
    #[test]
    fn terminal_states_reject_backwards_transitions() {
        use TaskState::*;
        for to in [Paused, Downloading, Queued] {
            assert!(!Completed.can_transition(to), "已完成 -> {to:?} 必须被拒绝");
        }
        for to in [Downloading, Paused, Completed] {
            assert!(!Error.can_transition(to), "出错 -> {to:?} 必须被拒绝");
        }
        // 正常流程必须放行
        assert!(Downloading.can_transition(Paused));
        assert!(Paused.can_transition(Probing));
        assert!(Probing.can_transition(Downloading));
        assert!(Downloading.can_transition(Completed));
        assert!(Completed.can_transition(Scheduled));
        assert!(Error.can_transition(Probing));
        // 同状态重复写入（幂等保存）永远允许
        for s in [
            Queued,
            Probing,
            Downloading,
            Paused,
            Completed,
            Error,
            Scheduled,
        ] {
            assert!(s.can_transition(s), "{s:?} 重复写入应允许");
        }
    }

    fn engine_in_temp(tag: &str) -> (Arc<Engine>, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "felldl-gen-{tag}-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        (Engine::new(&dir).expect("引擎初始化失败"), dir)
    }

    /// 过期代（恢复/取消之前的 worker）不得改状态、不得清 running。
    #[tokio::test]
    async fn stale_generation_cannot_write_state() {
        let (engine, dir) = engine_in_temp("stale");
        let rt = Runtime::new(test_task("t1", TaskState::Downloading));
        *rt.running.lock() = true;
        let stale = rt.next_generation();
        let fresh = rt.next_generation();
        assert!(!rt.is_current(stale), "被取代的代号必须失效");
        assert!(rt.is_current(fresh));

        let wrote = engine.commit_state(&rt, stale, TaskState::Paused, |t| t.speed = 0);
        assert!(!wrote, "过期代的状态写入应被丢弃");
        assert_eq!(
            rt.task.lock().state,
            TaskState::Downloading,
            "状态不得被改动"
        );
        assert!(
            *rt.running.lock(),
            "过期代不得清 running（否则并发槽被重复占用）"
        );

        let wrote = engine.commit_state(&rt, fresh, TaskState::Paused, |t| t.speed = 0);
        assert!(wrote, "当前代应能正常写状态");
        assert_eq!(rt.task.lock().state, TaskState::Paused);
        assert!(!engine.store.is_dead("t1"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 凭据只在内存与加密库：任务 JSON 不能出现明文，重开引擎要能回填。
    #[tokio::test]
    async fn task_json_never_contains_credentials() {
        let (engine, dir) = engine_in_temp("creds-json");
        let mut t = test_task("c1", TaskState::Paused);
        t.cookie = Some("SESSION-XYZ".into());
        t.password = Some("PW-XYZ".into());
        t.headers.insert("x-api-key".into(), "API-KEY-XYZ".into());
        engine.insert_task(t);
        engine.store.flush().expect("落盘应成功");

        let raw =
            std::fs::read_to_string(dir.join("tasks").join("c1.json")).expect("任务文件应存在");
        assert!(
            !raw.contains("SESSION-XYZ"),
            "任务 JSON 里不能有 cookie 明文"
        );
        assert!(!raw.contains("PW-XYZ"), "任务 JSON 里不能有密码明文");
        assert!(
            !raw.contains("API-KEY-XYZ"),
            "任务 JSON 里不能有自定义头明文"
        );

        let c = engine.creds.get("c1").expect("凭据应在加密库里");
        assert_eq!(c.cookie.as_deref(), Some("SESSION-XYZ"));
        assert_eq!(c.password.as_deref(), Some("PW-XYZ"));
        assert_eq!(
            c.headers.get("x-api-key").map(String::as_str),
            Some("API-KEY-XYZ")
        );

        engine.creds.remove("c1").unwrap();
        assert!(engine.creds.get("c1").is_none(), "删除任务要顺手清凭据");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 旧版本把凭据写在任务 JSON 里：启动时要迁入加密库，并立刻重写文件去掉明文。
    #[tokio::test]
    async fn legacy_plaintext_credentials_are_migrated() {
        let dir = std::env::temp_dir().join(format!(
            "felldl-creds-migrate-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("tasks")).unwrap();
        let legacy = serde_json::json!({
            "id": "old1",
            "url": "https://example.com/f.bin",
            "file_name": "f.bin",
            "save_dir": "/tmp",
            "save_path": "/tmp/f.bin",
            "state": "paused",
            "cookie": "LEGACY-COOKIE",
            "password": "LEGACY-PW",
        });
        std::fs::write(
            dir.join("tasks").join("old1.json"),
            serde_json::to_vec_pretty(&legacy).unwrap(),
        )
        .unwrap();

        let engine = Engine::new(&dir).expect("引擎应能启动");
        let c = engine.creds.get("old1").expect("明文凭据应已迁入加密库");
        assert_eq!(c.cookie.as_deref(), Some("LEGACY-COOKIE"));
        assert_eq!(c.password.as_deref(), Some("LEGACY-PW"));
        // 引擎内任务仍能正常用凭据
        let t = engine.get("old1").expect("任务应已载入");
        assert_eq!(t.cookie.as_deref(), Some("LEGACY-COOKIE"));

        engine.store.flush().unwrap();
        let raw = std::fs::read_to_string(dir.join("tasks").join("old1.json")).unwrap();
        assert!(!raw.contains("LEGACY-COOKIE"), "迁移后旧文件要去掉明文");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 分页：筛选语义与 UI 按钮一致（下载中含排队、暂停含定时），
    /// 同毫秒要有稳定顺序，总数与 has_more 不能把「当前页」当成全部。
    #[tokio::test]
    async fn page_filters_and_reports_totals() {
        use TaskState::*;
        let (engine, dir) = engine_in_temp("page");
        let rows: [(TaskState, Option<&str>); 7] = [
            (Downloading, None),
            (Queued, None),
            (Completed, Some("video")),
            (Completed, None),
            (Paused, None),
            (Error, None),
            (Scheduled, None),
        ];
        for (i, (state, cat)) in rows.iter().enumerate() {
            let mut t = test_task(&format!("t{i}"), *state);
            t.created_at = 1_000 + i as i64;
            t.category = cat.map(|c| c.to_string());
            engine.index_task(Runtime::new(t));
        }

        let p = engine.page("all", None, 0, 3);
        assert_eq!(p.total, 7);
        assert_eq!(p.items.len(), 3);
        assert!(p.has_more, "还有 4 条没取");
        assert_eq!(p.items[0].id, "t6", "created_at 倒序，最新在前");

        let tail = engine.page("all", None, 6, 3);
        assert_eq!(tail.items.len(), 1);
        assert!(!tail.has_more);

        assert_eq!(
            engine.page("downloading", None, 0, 50).total,
            2,
            "排队的也算下载中"
        );
        assert_eq!(
            engine.page("paused", None, 0, 50).total,
            2,
            "定时任务显示在暂停里"
        );
        assert_eq!(engine.page("completed", None, 0, 50).total, 2);
        assert_eq!(engine.page("all", Some("video"), 0, 50).total, 1);

        let st = engine.stats();
        assert_eq!(st.counts.all, 7);
        assert_eq!(st.counts.downloading, 2);
        assert_eq!(st.counts.completed, 2);
        assert_eq!(st.counts.paused, 1, "计数沿用原 UI 语义：不含定时");
        assert_eq!(st.counts.error, 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 版本号必须跟着每次状态写入前进，而且广播出去的快照与内存里的值一致。
    ///
    /// UI 的乱序判断完全依赖这个不变式：一旦版本号重复或倒退，
    /// 「旧快照盖新状态」的保护就会失效（重复时被当成同一份，倒退时误丢新数据）。
    #[tokio::test]
    async fn revision_advances_with_every_state_write() {
        let (engine, dir) = engine_in_temp("rev");
        let rt = Runtime::new(test_task("t1", TaskState::Paused));
        engine.index_task(rt.clone());
        let mut rx = engine.subscribe();

        let gen = rt.next_generation();
        assert!(engine.commit_state(&rt, gen, TaskState::Probing, |_| {}));
        assert!(engine.commit_state(&rt, gen, TaskState::Downloading, |_| {}));
        assert!(engine.commit_state(&rt, gen, TaskState::Paused, |_| {}));

        let mut revs = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            if let EngineEvent::TaskUpdated(t) = ev {
                revs.push(t.rev);
            }
        }
        assert_eq!(revs.len(), 3, "每次状态写入都应广播一次快照");
        assert!(
            revs.windows(2).all(|w| w[0] < w[1]),
            "版本号必须严格递增: {revs:?}"
        );
        assert_eq!(rt.task.lock().rev, *revs.last().unwrap());

        // 高频进度落盘也要推进版本号：它是「任务内容变了」的另一种写法，
        // 漏掉的话 UI 会认为快照比手里的进度更新，把进度打回去。
        let before = rt.task.lock().rev;
        engine.persist_progress(&rt);
        assert!(rt.task.lock().rev > before, "进度落盘也必须推进版本号");

        // 快照带的就是内存里的版本号，不会低于已经广播出去的值
        let snap = engine.snapshot();
        assert_eq!(snap.len(), 1);
        assert_eq!(snap[0].rev, rt.task.lock().rev);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 已删除的任务：任何代号都不能把它写回来。
    #[tokio::test]
    async fn deleted_task_rejects_state_writes() {
        let (engine, dir) = engine_in_temp("deleted");
        let rt = Runtime::new(test_task("gone", TaskState::Downloading));
        let gen = rt.next_generation();
        *rt.running.lock() = true;
        engine.store.delete_task("gone").expect("删除应成功");

        let wrote = engine.commit_state(&rt, gen, TaskState::Paused, |t| t.downloaded = 1);
        assert!(!wrote, "已删除任务的状态写入应被丢弃");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 活跃索引跟着状态走：终态离开、暂停保留、删除后彻底消失。
    ///
    /// 索引是 tick 的唯一遍历对象，一旦它漏掉「该关注的」任务，进度就停了；
    /// 一旦它留下「已完成的」，历史越多 CPU 越白烧 —— 两个方向都要守住。
    #[tokio::test]
    async fn live_index_tracks_state_and_removal() {
        let (engine, dir) = engine_in_temp("live");
        let rt = Runtime::new(test_task("t1", TaskState::Queued));
        engine.index_task(rt.clone());
        assert!(engine.live.lock().contains("t1"), "新建任务应进入活跃索引");
        assert_eq!(
            engine.transferring_count(),
            0,
            "排队中不算在传，别挂前台服务"
        );

        let gen = rt.next_generation();
        assert!(engine.commit_state(&rt, gen, TaskState::Probing, |_| {}));
        assert!(engine.commit_state(&rt, gen, TaskState::Downloading, |_| {}));
        assert!(
            engine.live.lock().contains("t1"),
            "运行中的任务必须在活跃索引里（否则进度不再上报）"
        );
        assert_eq!(
            engine.transferring_count(),
            1,
            "下载中要算在传，前台服务得起来"
        );

        assert!(engine.commit_state(&rt, gen, TaskState::Completed, |_| {}));
        assert!(!engine.live.lock().contains("t1"), "完成后必须离开活跃索引");
        assert!(engine.tasks.lock().contains_key("t1"), "任务本身仍在表里");
        assert_eq!(
            engine.transferring_count(),
            0,
            "结束时必须归零，否则前台服务会一直挂着"
        );

        // 周期同步 / 手动重开：终态重新回到活跃
        assert!(engine.commit_state(&rt, gen, TaskState::Scheduled, |_| {}));
        assert!(
            engine.live.lock().contains("t1"),
            "重新调度后应回到活跃索引"
        );
        assert!(engine.commit_state(&rt, gen, TaskState::Probing, |_| {}));
        assert!(engine.commit_state(&rt, gen, TaskState::Downloading, |_| {}));
        assert!(engine.commit_state(&rt, gen, TaskState::Paused, |_| {}));
        assert!(
            engine.live.lock().contains("t1"),
            "暂停的任务保留在索引里，靠它补发快照"
        );
        assert_eq!(
            engine.transferring_count(),
            0,
            "暂停后不该继续占着前台服务（否则通知永远消不掉）"
        );

        engine.unindex_task("t1");
        assert!(!engine.tasks.lock().contains_key("t1"));
        assert!(!engine.live.lock().contains("t1"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 可重试的网络错误要自己安排一次重试，并把「会不会自己好」写进人话。
    #[tokio::test]
    async fn retryable_failure_schedules_retry() {
        let (engine, dir) = engine_in_temp("retry-net");
        let rt = Runtime::new(test_task("t1", TaskState::Downloading));
        engine.index_task(rt.clone());
        engine.tasks.lock().insert("t1".to_string(), rt.clone());

        let err = anyhow::Error::new(crate::error::FellError::new(
            crate::error::ErrorKind::Network,
            "网络错误：connection reset",
        ));
        engine.fail_task("t1", None, &err);

        let t = engine.get("t1").expect("任务还在");
        assert_eq!(t.state, TaskState::Error);
        assert_eq!(t.retryable, Some(true), "网络错误必须标成可重试");
        let msg = t.error.unwrap_or_default();
        assert!(
            msg.contains("自动重试将在 2 秒后"),
            "要告诉用户会自己重试：{msg}"
        );
        assert_eq!(engine.retry_waiting(), 1, "应已排上一次重试");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 404 这类重试没意义的错误不许排重试：否则「立刻知道结果」被拖成「三分钟后还是失败」。
    #[tokio::test]
    async fn non_retryable_failure_does_not_schedule_retry() {
        let (engine, dir) = engine_in_temp("retry-404");
        let rt = Runtime::new(test_task("t1", TaskState::Downloading));
        engine.index_task(rt.clone());
        engine.tasks.lock().insert("t1".to_string(), rt.clone());

        let err = anyhow::Error::new(crate::error::FellError::http(404, "文件不存在"));
        engine.fail_task("t1", None, &err);

        let t = engine.get("t1").expect("任务还在");
        assert_eq!(t.state, TaskState::Error);
        assert_eq!(t.retryable, Some(false));
        assert!(
            !t.error.unwrap_or_default().contains("自动重试"),
            "不可重试的错误不该出现「稍后会重试」的承诺"
        );
        assert_eq!(engine.retry_waiting(), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 断网时排期要挂起并改文案：不能一边没网一边把 5 次预算烧光。
    #[tokio::test]
    async fn offline_failure_says_it_waits_for_network() {
        let (engine, dir) = engine_in_temp("retry-offline");
        let rt = Runtime::new(test_task("t1", TaskState::Downloading));
        engine.index_task(rt.clone());
        engine.tasks.lock().insert("t1".to_string(), rt.clone());

        engine.set_network_available(false);
        let err = anyhow::Error::new(crate::error::FellError::new(
            crate::error::ErrorKind::Network,
            "网络错误：unreachable",
        ));
        engine.fail_task("t1", None, &err);

        let msg = engine.get("t1").and_then(|t| t.error).unwrap_or_default();
        assert!(msg.contains("网络恢复后重试"), "断网文案要不同：{msg}");
        assert_eq!(engine.retry_waiting(), 1, "排期仍在，只是等着网络");
        engine.set_network_available(true);
        assert!(engine.network_available());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 用户按了暂停，自动重试必须让位——不能过几秒把任务自己拉起来。
    #[tokio::test]
    async fn pause_cancels_pending_retry() {
        let (engine, dir) = engine_in_temp("retry-pause");
        let rt = Runtime::new(test_task("t1", TaskState::Downloading));
        engine.index_task(rt.clone());
        engine.tasks.lock().insert("t1".to_string(), rt.clone());

        let err = anyhow::Error::new(crate::error::FellError::new(
            crate::error::ErrorKind::Timeout,
            "连接超时",
        ));
        engine.fail_task("t1", None, &err);
        assert_eq!(engine.retry_waiting(), 1);

        engine.pause("t1").await.expect("暂停调用应成功");
        assert_eq!(
            engine.retry_waiting(),
            0,
            "暂停后不得再留排期，否则用户的选择会被自动重试推翻"
        );
        // 错误态本来就没有「暂停」这个动作（状态机不把它改成 Paused），
        // 这里只关心排期被清掉：用户表达「别动它」之后不许再自己重试
        assert_eq!(engine.get("t1").unwrap().state, TaskState::Error);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 通知栏「暂停」= 暂停所有「在跑或排队」的，但别碰用户设的定时与终态。
    #[tokio::test]
    async fn pause_all_live_covers_running_and_queued_only() {
        let (engine, dir) = engine_in_temp("pauseall");
        // 直接放进表与索引：pause 只读状态、不需要真的跑网络
        for (id, st) in [
            ("run", TaskState::Downloading),
            ("queued", TaskState::Queued),
            ("scheduled", TaskState::Scheduled),
            ("paused", TaskState::Paused),
            ("done", TaskState::Completed),
        ] {
            let rt = Runtime::new(test_task(id, st));
            engine.index_task(rt.clone());
            engine.tasks.lock().insert(id.to_string(), rt);
        }

        let n = engine.pause_all_live().await;
        assert_eq!(n, 2, "只该暂停「在跑」和「排队」两条");
        assert_eq!(engine.get("run").unwrap().state, TaskState::Paused);
        assert_eq!(engine.get("queued").unwrap().state, TaskState::Paused);
        assert_eq!(
            engine.get("scheduled").unwrap().state,
            TaskState::Scheduled,
            "定时任务是用户的显式安排，不能被一次「暂停」悄悄改成普通暂停"
        );
        assert_eq!(engine.get("paused").unwrap().state, TaskState::Paused);
        assert_eq!(engine.get("done").unwrap().state, TaskState::Completed);
        assert_eq!(engine.transferring_count(), 0, "暂停后不该再挂前台服务");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// tick 的选取只与活跃任务数有关：几千条历史也不参与本轮任何工作。
    ///
    /// 回归护栏：如果有人把全表扫描加回 `pick_tick_targets`，
    /// `examined` 会从 3 跳到 2003，这条断言立刻失败。
    #[tokio::test]
    async fn tick_only_scans_live_tasks() {
        let (engine, dir) = engine_in_temp("tick-index");
        // 模拟大量历史：直接进内存索引，不写盘（每个任务一个 JSON 文件太慢）
        for i in 0..2000 {
            let state = if i % 2 == 0 {
                TaskState::Completed
            } else {
                TaskState::Error
            };
            engine.index_task(Runtime::new(test_task(&format!("old{i}"), state)));
        }
        engine.index_task(Runtime::new(test_task("q1", TaskState::Queued)));
        engine.index_task(Runtime::new(test_task("q2", TaskState::Queued)));
        let running = Runtime::new(test_task("run", TaskState::Downloading));
        *running.running.lock() = true;
        engine.index_task(running);

        assert_eq!(engine.tasks.lock().len(), 2003, "历史确实在任务表里");
        assert_eq!(engine.live.lock().len(), 3, "只有非终态任务进活跃索引");

        let last = HashMap::new();
        let targets = engine.pick_tick_targets(&last);
        assert_eq!(targets.examined, 3, "每轮只检查活跃任务，不扫 2000 条历史");
        assert_eq!(targets.running.len(), 1);
        assert_eq!(targets.queued.len(), 2);
        assert_eq!(
            targets.fresh.len(),
            2,
            "非运行任务补一次完整快照，运行中的走进度通道"
        );
        assert!(targets.due.is_empty());

        // 定时任务到点才进 due
        let st = Runtime::new(test_task("sch", TaskState::Scheduled));
        st.task.lock().scheduled_at = Some(now_ms() - 1);
        engine.index_task(st);
        let targets = engine.pick_tick_targets(&last);
        assert_eq!(targets.due, vec!["sch".to_string()]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 到期任务走堆：失效条目（改过时间、被暂停）必须丢掉，否则会被重复拉起。
    #[tokio::test]
    async fn schedule_heap_drops_stale_entries() {
        let (engine, dir) = engine_in_temp("sched-heap");
        let now = now_ms();
        let rt = Runtime::new(test_task("s1", TaskState::Scheduled));
        rt.task.lock().scheduled_at = Some(now - 1);
        engine.index_task(rt.clone());
        assert_eq!(
            engine.take_due_scheduled(now),
            vec!["s1".to_string()],
            "到点的定时任务应被取出"
        );

        // 用户把时间往后改：堆里的旧条目还在，但不能被当成「到点」
        engine.note_schedule("s1", now - 1);
        rt.task.lock().scheduled_at = Some(now + 60_000);
        assert!(
            engine.take_due_scheduled(now).is_empty(),
            "改过时间的旧条目必须失效"
        );

        // 暂停同理：堆是派生索引，真实状态才是事实
        engine.note_schedule("s1", now - 1);
        {
            let mut t = rt.task.lock();
            t.scheduled_at = Some(now - 1);
            t.state = TaskState::Paused;
        }
        assert!(
            engine.take_due_scheduled(now).is_empty(),
            "暂停的任务不该被定时任务拉起"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 空闲时不该每 500ms 醒一次；只剩定时任务时睡到最近到期点。
    #[tokio::test]
    async fn tick_sleeps_when_idle() {
        let (engine, dir) = engine_in_temp("tick-idle");
        assert_eq!(
            engine.next_tick_delay(),
            std::time::Duration::from_secs(30),
            "完全空闲应等 30s 兜底，而不是 500ms 空转"
        );

        engine.index_task(Runtime::new(test_task("q", TaskState::Queued)));
        assert_eq!(
            engine.next_tick_delay(),
            std::time::Duration::from_millis(500),
            "排队任务要按 500ms 跟进"
        );

        engine.tasks.lock().remove("q");
        engine.live.lock().remove("q");
        let s = Runtime::new(test_task("s", TaskState::Scheduled));
        s.task.lock().scheduled_at = Some(now_ms() + 5_000);
        engine.index_task(s);
        let d = engine.next_tick_delay();
        assert!(
            d > std::time::Duration::from_millis(500) && d <= std::time::Duration::from_secs(30),
            "只有定时任务时应睡到到期点，实际 {d:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 性能护栏：定时任务很多时，单轮 tick 的选取要保持在毫秒级。
    ///
    /// 真正省掉的是**唤醒次数**：改之前不管有没有活都 500ms 一轮（120 次/分钟），
    /// 现在只剩将来才到点的定时任务时睡到到期点（封顶 30s，即 2 次/分钟）。
    /// 这里量的是「一轮本身的代价」，防止有人把 O(n) 的加锁扫描加回来。
    #[tokio::test]
    async fn tick_pick_cost_stays_flat_with_many_scheduled() {
        let (engine, dir) = engine_in_temp("tick-many-sched");
        let future = now_ms() + 3_600_000;
        for i in 0..5000 {
            let rt = Runtime::new(test_task(&format!("s{i}"), TaskState::Scheduled));
            rt.task.lock().scheduled_at = Some(future);
            engine.index_task(rt);
        }

        let empty = HashMap::new();
        let t0 = std::time::Instant::now();
        for _ in 0..20 {
            let _ = engine.pick_tick_targets(&empty);
        }
        let per_round = t0.elapsed() / 20;
        eprintln!("[perf] 5000 个未来定时任务，单轮 pick 耗时 {per_round:?}");
        assert!(
            per_round < std::time::Duration::from_millis(50),
            "单轮选取不该随定时任务数量爆炸，实际 {per_round:?}"
        );
        // 而且这些任务都在将来：一轮里不会误触发
        assert!(engine.take_due_scheduled(now_ms()).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// BT 索引独立于活跃索引：做完的种子仍要做种，必须还能被 rqbit 轮询到，
    /// 但不再占用进度 tick。
    #[tokio::test]
    async fn bt_index_keeps_seeding_tasks() {
        let (engine, dir) = engine_in_temp("bt-index");
        let mut done = test_task("bt1", TaskState::Completed);
        done.kind = TaskKind::Bt;
        engine.index_task(Runtime::new(done));
        assert!(engine.bt_ids.lock().contains("bt1"), "BT 任务进 BT 索引");
        assert!(
            !engine.live.lock().contains("bt1"),
            "做完的种子不进活跃索引"
        );

        let mut active = test_task("bt2", TaskState::Downloading);
        active.kind = TaskKind::Bt;
        engine.index_task(Runtime::new(active));
        assert!(engine.bt_ids.lock().contains("bt2"));
        assert!(engine.live.lock().contains("bt2"));

        // 删除后两个索引都要清干净
        engine.unindex_task("bt1");
        assert!(!engine.bt_ids.lock().contains("bt1"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 续传验证器比对：强 ETag 优先，没有 ETag 时用 Last-Modified 兜底。
    #[test]
    fn validators_prefer_etag_then_last_modified() {
        // 强 ETag 相同 → 放行
        assert!(check_validators(Some("\"v1\""), None, Some("\"v1\""), None).is_ok());
        // 强 ETag 不同 → 拒绝（服务器忽略 If-Range 仍回 206 的情形）
        let e = check_validators(Some("v1"), None, Some("v2"), None).unwrap_err();
        assert_eq!(crate::error::classify(&e).code, "integrity");

        // 没有 ETag，Last-Modified 变了 → 拒绝
        let lm = "Wed, 21 Oct 2015 07:28:00 GMT";
        let newer = "Thu, 22 Oct 2015 07:28:00 GMT";
        assert!(check_validators(None, Some(lm), None, Some(lm)).is_ok());
        let e = check_validators(None, Some(lm), None, Some(newer)).unwrap_err();
        assert_eq!(crate::error::classify(&e).code, "integrity");

        // 响应两个验证器都没给：无法判断，不能误伤
        assert!(check_validators(None, Some(lm), None, None).is_ok());
        // 期望值为空：等同没有可比的验证器
        assert!(check_validators(Some(""), Some(""), None, Some(newer)).is_ok());
    }

    /// 弱 ETag 不能当成强 ETag 的等价物：RFC 7233 规定 If-Range 只接受强验证器，
    /// 拼错字节的代价远大于多下一次。
    #[test]
    fn weak_etag_is_not_equal_to_strong() {
        let e = check_validators(Some("\"v1\""), None, Some("W/\"v1\""), None).unwrap_err();
        assert_eq!(crate::error::classify(&e).code, "integrity");
    }

    /// 性能基线：进度增量本身的生成成本。
    ///
    /// tick 每 500ms 对每个活跃任务做一次「更新字段 + 生成 TaskProgress」。
    /// 单独量 `progress_snapshot()` 是为了回答一个具体问题：值不值得为了
    /// 「免 clone」去改 `TaskProgress` 的传输契约（要同时改 core 与 UI 的合并逻辑）。
    /// 只有单次成本接近或超过 tick 周期的千分之一，改契约才划算。
    #[test]
    fn progress_snapshot_cost_baseline() {
        let mut t = test_task("p", TaskState::Downloading);
        t.size = Some(512 << 20);
        t.downloaded = 200 << 20;
        t.segments = (0..16u64)
            .map(|i| Segment {
                index: i as usize,
                start: i * 32_000_000,
                end: (i + 1) * 32_000_000 - 1,
                done: 12_500_000,
            })
            .collect();

        const N: u32 = 50_000;
        let t0 = std::time::Instant::now();
        for _ in 0..N {
            std::hint::black_box(t.progress_snapshot());
        }
        let snap = t0.elapsed() / N;

        // 对照：`for_ui()` 是完整 Task 的浅深拷贝 + 脱敏，作为「改契约能省多少」的上界
        let t1 = std::time::Instant::now();
        for _ in 0..N {
            std::hint::black_box(t.for_ui());
        }
        let full = t1.elapsed() / N;

        eprintln!("[perf] 16 分片任务：progress_snapshot {snap:?}/次，完整 for_ui {full:?}/次");
        assert!(
            snap < std::time::Duration::from_millis(1),
            "progress_snapshot 不该成为 tick 热点，实际 {snap:?}"
        );
    }

    /// 停滞的进度不该每 500ms 重复推送，但「降速到 0」那一条必须发出去。
    #[test]
    fn redundant_progress_is_skipped_only_after_speed_drops_to_zero() {
        // 还在推进：必须发（哪怕当前速度算出来是 0，因为有新字节）
        assert!(!Engine::progress_is_redundant(100, 0, 200));
        // 字节没动但上一轮还有速度：这一条就是「降速到 0」的通知，必须发
        assert!(!Engine::progress_is_redundant(100, 5_000, 100));
        // 字节没动且上一条已经是 0 速度：与上一条逐字节相同，跳过
        assert!(Engine::progress_is_redundant(100, 0, 100));
    }

    /// 端到端：定时任务到点必须被真正拉起，而不只是「算出了该等多久」。
    ///
    /// 这条盯的是「堆 pop 之后必须推进状态」：只 pop 不 resume 的话，
    /// 堆里没了条目、`scheduled_at` 又已经过去，这个任务就再也不会触发。
    #[tokio::test]
    async fn scheduled_task_leaves_scheduled_when_due() {
        let (engine, dir) = engine_in_temp("sched-e2e");
        let mut t = test_task("due1", TaskState::Scheduled);
        // 刻意指向必然连不上的地址：本测试只关心「状态离开 Scheduled」，
        // 不关心下载是否成功（连接失败会正常落到 Error，那也是离开 Scheduled）。
        t.url = "http://127.0.0.1:1/never".into();
        t.scheduled_at = Some(now_ms() - 1);
        engine.index_task(Runtime::new(t));

        let targets = engine.pick_tick_targets(&HashMap::new());
        assert_eq!(
            targets.due,
            vec!["due1".to_string()],
            "到点任务应被到期堆取出"
        );
        for id in targets.due {
            let _ = engine.resume(&id).await;
        }

        let state = engine.get("due1").expect("任务还在").state;
        assert_ne!(
            state,
            TaskState::Scheduled,
            "到点后仍停在 Scheduled：堆已 pop，这个定时任务再也不会被触发"
        );
        let _ = engine.cancel("due1", false).await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 兜底路径：堆条目已 pop、任务却仍是 Scheduled，必须重新入堆且**延后**，
    /// 否则这个定时任务永久失踪或变成每轮空转。
    #[tokio::test]
    async fn stale_due_task_gets_requeued_with_delay() {
        let (engine, dir) = engine_in_temp("sched-requeue");
        let mut t = test_task("r1", TaskState::Scheduled);
        t.scheduled_at = Some(now_ms() - 1);
        engine.index_task(Runtime::new(t));
        // 模拟「take_due_scheduled 已经 pop 掉」：清空堆，只剩任务本身仍定时
        engine.sched_due.lock().clear();

        assert!(
            engine.requeue_if_still_scheduled("r1", 5_000),
            "仍是 Scheduled 的任务必须重新入堆"
        );
        assert!(
            engine.take_due_scheduled(now_ms()).is_empty(),
            "重入堆必须延后，不能在下一轮立刻又到期"
        );
        assert_eq!(
            engine.take_due_scheduled(now_ms() + 5_100),
            vec!["r1".to_string()],
            "延后到点后应能再次被取出，而不是被永久丢弃"
        );

        // 已被推进的任务不该被重入堆，否则会「下载中又被定时拉起」一次
        engine.tasks.lock().get("r1").unwrap().task.lock().state = TaskState::Queued;
        assert!(!engine.requeue_if_still_scheduled("r1", 5_000));
        let _ = std::fs::remove_dir_all(&dir);
    }
}

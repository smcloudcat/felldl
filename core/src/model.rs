//! 数据模型：任务、分片、设置、代理、事件

use serde::{Deserialize, Serialize};

pub type TaskId = String;

/// 任务状态机
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TaskState {
    /// 已排队，等待调度（受最大并发数限制）
    Queued,
    /// 正在探测服务器信息
    Probing,
    /// 正在下载
    Downloading,
    /// 已暂停（可续传）
    Paused,
    /// 已完成
    Completed,
    /// 出错
    Error,
    /// 定时等待中
    Scheduled,
}

impl TaskState {
    pub fn is_active(self) -> bool {
        matches!(self, TaskState::Probing | TaskState::Downloading)
    }
    pub fn is_terminal(self) -> bool {
        matches!(self, TaskState::Completed | TaskState::Error)
    }

    /// 状态机：这次迁移是否成立。
    ///
    /// 这里**只拦明显回退**（终态被打回运行/暂停），不是业务规则全集：
    /// 同一状态重复写入永远允许，正常流程里的迁移都放行。
    /// 作用是兜住「旧 generation 的迟到快照 / 删除后残留 worker」——
    /// 它们想写回 Downloading 或 Paused 时会被拒绝，而不是覆盖用户刚做的决定。
    pub fn can_transition(self, to: TaskState) -> bool {
        use TaskState::*;
        if self == to {
            return true;
        }
        match self {
            // 排队/定时都还没真正开始，任何状态都可能是用户下一步操作
            Queued | Scheduled => true,
            Probing => true,
            Downloading => true,
            // 暂停后可以继续/重排/报错，但不会被「悄悄变回运行中」
            Paused => matches!(to, Probing | Queued | Downloading | Scheduled | Error),
            // 终态只能被「重新开始」或「周期同步」带走
            Completed => matches!(to, Scheduled | Probing),
            Error => matches!(to, Probing | Queued | Scheduled),
        }
    }
}

/// 单个分段。`end` 为**闭区间**末尾字节偏移。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Segment {
    pub index: usize,
    pub start: u64,
    pub end: u64,
    /// 该段已写入的字节数（续传基准）
    #[serde(default)]
    pub done: u64,
}

impl Segment {
    pub fn len(&self) -> u64 {
        self.end.saturating_sub(self.start) + 1
    }
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
    pub fn is_done(&self) -> bool {
        self.done >= self.len()
    }
    /// 下一段真实待写的起点
    pub fn cursor(&self) -> u64 {
        self.start + self.done
    }
}

/// 断点可信锚：记录「上次保存进度时」落盘文件的样子。
///
/// 分片进度（`Segment::done`）本身不包含任何文件证据：文件被删掉、被截短、
/// 或被同名文件替换后，进度仍然声称「已下完 100MB」，续传会直接跳过这些分片，
/// 结果是一个稀疏文件冒充已完成的下载。恢复前用这个锚点核对文件身份，
/// 对不上就把进度整体作废重下。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResumeAnchor {
    /// 上次记录时的文件长度（字节）
    pub len: u64,
    /// 文件创建时间（毫秒时间戳）。平台不提供时写 0，此时只能靠长度判断
    #[serde(default)]
    pub created_ms: i64,
}

impl ResumeAnchor {
    /// 与当前文件元数据是否仍匹配。
    ///
    /// - 长度变短 → 文件被截断，进度无效
    /// - 创建时间与锚点不同 → 文件被删除后重建（长度可能恰好相同），进度同样无效
    ///
    ///   长度变长是允许的（分片预分配会把文件拉到总长度）。
    pub fn still_matches(&self, current: &ResumeAnchor) -> bool {
        if current.len < self.len {
            return false;
        }
        if self.created_ms != 0 && current.created_ms != 0 && self.created_ms != current.created_ms
        {
            return false;
        }
        true
    }
}

/// 代理配置
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProxyConfig {
    #[serde(default)]
    pub enabled: bool,
    /// "http" | "socks5"
    #[serde(default = "default_proxy_kind")]
    pub kind: String,
    #[serde(default)]
    pub host: String,
    #[serde(default)]
    pub port: u16,
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub password: String,
    /// 逗号分隔的不走代理的域名
    #[serde(default)]
    pub no_proxy: String,
}

fn default_proxy_kind() -> String {
    "http".into()
}

impl Default for ProxyConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            kind: default_proxy_kind(),
            host: String::new(),
            port: 7890,
            username: String::new(),
            password: String::new(),
            no_proxy: String::new(),
        }
    }
}

impl ProxyConfig {
    /// 生成 reqwest 可用的代理 URL
    pub fn to_url(&self) -> Option<String> {
        if !self.enabled || self.host.trim().is_empty() {
            return None;
        }
        let scheme = match self.kind.as_str() {
            "socks5" => "socks5h",
            _ => "http",
        };
        let auth = if self.username.is_empty() {
            String::new()
        } else {
            format!("{}:{}@", self.username, self.password)
        };
        Some(format!(
            "{}://{}{}:{}",
            scheme,
            auth,
            self.host.trim(),
            self.port
        ))
    }
}

/// 全局设置
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Settings {
    #[serde(default = "default_download_dir")]
    pub download_dir: String,
    /// 同时下载的任务数上限
    #[serde(default = "default_max_concurrent")]
    pub max_concurrent_tasks: usize,
    /// 新任务的默认连接数
    #[serde(default = "default_connections")]
    pub default_connections: usize,
    /// 全局限速（字节/秒），0 表示不限
    #[serde(default)]
    pub global_speed_limit: u64,
    #[serde(default)]
    pub proxy: ProxyConfig,
    /// "light" | "dark" | "system"
    #[serde(default = "default_theme")]
    pub theme: String,
    /// 浏览器集成：本地 HTTP API 是否启用
    #[serde(default = "default_true")]
    pub api_enabled: bool,
    #[serde(default = "default_api_port")]
    pub api_port: u16,
    /// API 访问令牌（空则自动生成）
    #[serde(default)]
    pub api_token: String,
    /// 下载完成后弹出系统通知
    #[serde(default = "default_true")]
    pub notify_on_complete: bool,
    #[serde(default = "default_ua")]
    pub user_agent: String,
    /// 添加任务后是否立即开始
    #[serde(default = "default_true")]
    pub auto_start: bool,
    /// 下载分类规则（按顺序匹配，第一个命中的生效）
    #[serde(default = "default_categories")]
    pub categories: Vec<Category>,
    /// 全部下载完成后执行的动作："none" | "shutdown" | "sleep"
    #[serde(default)]
    pub after_complete: String,
    /// 绑定的本地网络接口 IP（空 = 自动选择）；支持 IPv4 / IPv6
    #[serde(default)]
    pub bind_ip: String,
    /// 浏览器扩展下载面板显示方式："notify" | "minimize" | "none"
    #[serde(default = "default_browser_panel")]
    pub browser_panel: String,
    /// 界面皮肤（强调色主题）："mint" | "blue" | "green" | "purple" | "orange" | "custom"
    #[serde(default = "default_skin")]
    pub ui_skin: String,
    /// 自定义强调色（ui_skin = "custom" 时生效），形如 "#2fb98b"；空则退回默认
    #[serde(default)]
    pub ui_accent: String,
    /// 按钮风格："rounded" | "flat" | "outline"
    #[serde(default = "default_btn_style")]
    pub btn_style: String,
    /// 任务卡片显示的信息项（顺序即显示顺序）
    #[serde(default = "default_task_meta")]
    pub task_meta: Vec<String>,
    /// DNS 模式："system"（跟随系统） | "custom"（使用下方自定义服务器）
    #[serde(default = "default_dns_mode")]
    pub dns_mode: String,
    /// 自定义 DNS 服务器，逗号/空格分隔。
    ///
    /// 支持 IP（`1.1.1.1`、`8.8.8.8:5353`）、`tcp://` 前缀，
    /// 以及 DoH 端点（`https://doh.lwcat.cn/dns-query`）。
    #[serde(default)]
    pub dns_servers: String,
    /// 自定义背景图片的本地路径（空 = 不使用）
    #[serde(default)]
    pub ui_background: String,
    /// 背景模糊半径（px，0~40）
    #[serde(default = "default_ui_blur")]
    pub ui_blur: u32,
    /// 背景遮罩浓度（0~90，百分比）
    #[serde(default = "default_ui_dim")]
    pub ui_dim: u32,
    /// 面板不透明度（40~100，百分比，越小越通透）
    #[serde(default = "default_ui_glass")]
    pub ui_glass: u32,
    /// 是否为 GitHub 等站点启用镜像加速（默认关闭）
    #[serde(default)]
    pub mirror_enabled: bool,
    /// 镜像线路："auto" | "ghfast" | "ghproxy" | "hf" | "custom"
    #[serde(default = "default_mirror_mode")]
    pub mirror_mode: String,
    /// 自定义镜像前缀（mirror_mode = "custom" 时生效），如 "https://ghfast.top/"
    #[serde(default)]
    pub mirror_custom: String,
    /// 应用内更新的下载线路："auto"（直连失败/过慢自动换镜像）| "direct"（只直连）
    /// | "custom"（只用 update_mirror_custom）。更新包有签名与 sha256 兜底，
    /// 走镜像不存在被投毒的风险。
    #[serde(default = "default_update_source")]
    pub update_source: String,
    /// 自定义更新镜像前缀，如 "https://ghfast.top/"（update_source = "custom" 时生效）
    #[serde(default)]
    pub update_mirror_custom: String,
    /// 开发模式：记录 info/debug 级日志，并在设置页显示日志与崩溃报告
    #[serde(default)]
    pub dev_mode: bool,
    /// 日志级别："error" | "warn" | "info" | "debug" | "trace"
    ///
    /// 开发模式关闭时实际只记 warn 及以上，避免普通用户被日志占盘。
    #[serde(default = "default_log_level")]
    pub log_level: String,
    /// 日志保留天数（1~30）
    #[serde(default = "default_log_keep_days")]
    pub log_keep_days: u32,
}

fn default_log_level() -> String {
    "debug".into()
}

fn default_log_keep_days() -> u32 {
    7
}

fn default_update_source() -> String {
    "auto".into()
}

fn default_mirror_mode() -> String {
    "auto".into()
}

/// 下载分类规则
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Category {
    pub name: String,
    /// 扩展名列表（不含点，小写）
    #[serde(default)]
    pub extensions: Vec<String>,
    /// 站点匹配（子串匹配 URL host，可选）
    #[serde(default)]
    pub site_pattern: Option<String>,
    /// 该分类的独立保存目录（空 = 跟随默认目录）
    #[serde(default)]
    pub save_dir: Option<String>,
}

fn default_categories() -> Vec<Category> {
    vec![
        Category {
            name: "视频".into(),
            extensions: vec![
                "mp4", "mkv", "avi", "mov", "webm", "flv", "ts", "m3u8", "wmv",
            ]
            .into_iter()
            .map(String::from)
            .collect(),
            site_pattern: None,
            save_dir: None,
        },
        Category {
            name: "音乐".into(),
            extensions: vec!["mp3", "flac", "wav", "aac", "ogg", "m4a", "ape"]
                .into_iter()
                .map(String::from)
                .collect(),
            site_pattern: None,
            save_dir: None,
        },
        Category {
            name: "文档".into(),
            extensions: vec![
                "pdf", "doc", "docx", "xls", "xlsx", "ppt", "pptx", "txt", "md", "epub", "mobi",
            ]
            .into_iter()
            .map(String::from)
            .collect(),
            site_pattern: None,
            save_dir: None,
        },
        Category {
            name: "压缩包".into(),
            extensions: vec!["zip", "rar", "7z", "tar", "gz", "bz2", "xz", "iso"]
                .into_iter()
                .map(String::from)
                .collect(),
            site_pattern: None,
            save_dir: None,
        },
        Category {
            name: "程序".into(),
            extensions: vec!["exe", "msi", "apk", "dmg", "appimage", "deb", "rpm"]
                .into_iter()
                .map(String::from)
                .collect(),
            site_pattern: None,
            save_dir: None,
        },
        Category {
            name: "图片".into(),
            extensions: vec!["jpg", "jpeg", "png", "gif", "webp", "bmp", "svg"]
                .into_iter()
                .map(String::from)
                .collect(),
            site_pattern: None,
            save_dir: None,
        },
    ]
}
fn default_browser_panel() -> String {
    "notify".into()
}
fn default_skin() -> String {
    "mint".into()
}
fn default_btn_style() -> String {
    "rounded".into()
}
fn default_task_meta() -> Vec<String> {
    vec![
        "size".into(),
        "speed".into(),
        "eta".into(),
        "mirrors".into(),
        "date".into(),
    ]
}
fn default_dns_mode() -> String {
    "system".into()
}
fn default_ui_blur() -> u32 {
    18
}
fn default_ui_dim() -> u32 {
    32
}
fn default_ui_glass() -> u32 {
    78
}

fn default_download_dir() -> String {
    default_download_dir_impl()
}
fn default_max_concurrent() -> usize {
    3
}
fn default_connections() -> usize {
    16
}
fn default_theme() -> String {
    "light".into()
}
fn default_true() -> bool {
    true
}
fn default_api_port() -> u16 {
    8899
}
fn default_ua() -> String {
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36".into()
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            download_dir: default_download_dir_impl(),
            max_concurrent_tasks: default_max_concurrent(),
            default_connections: default_connections(),
            global_speed_limit: 0,
            proxy: ProxyConfig::default(),
            theme: default_theme(),
            api_enabled: true,
            api_port: default_api_port(),
            api_token: String::new(),
            notify_on_complete: true,
            user_agent: default_ua(),
            auto_start: true,
            categories: default_categories(),
            after_complete: "none".into(),
            bind_ip: String::new(),
            browser_panel: default_browser_panel(),
            ui_skin: default_skin(),
            ui_accent: String::new(),
            btn_style: default_btn_style(),
            task_meta: default_task_meta(),
            dns_mode: default_dns_mode(),
            dns_servers: String::new(),
            ui_background: String::new(),
            ui_blur: default_ui_blur(),
            ui_dim: default_ui_dim(),
            ui_glass: default_ui_glass(),
            mirror_enabled: false,
            mirror_mode: default_mirror_mode(),
            mirror_custom: String::new(),
            update_source: default_update_source(),
            update_mirror_custom: String::new(),
            dev_mode: false,
            log_level: default_log_level(),
            log_keep_days: default_log_keep_days(),
        }
    }
}

fn default_download_dir_impl() -> String {
    #[cfg(windows)]
    {
        if let Ok(p) = std::env::var("USERPROFILE") {
            return format!("{p}\\Downloads");
        }
    }
    #[cfg(target_os = "android")]
    {
        return "/storage/emulated/0/Download".into();
    }
    #[allow(unreachable_code)]
    {
        if let Ok(p) = std::env::var("HOME") {
            return format!("{p}/Downloads");
        }
        ".".into()
    }
}

/// 任务类型
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TaskKind {
    /// 普通 HTTP(S) 多线程下载
    #[default]
    Http,
    /// BitTorrent（磁力 / 种子文件）
    Bt,
    /// HLS 直播/点播（m3u8 分片合并）
    Hls,
    /// FTP / FTPS（单流 + REST 续传）
    Ftp,
    /// SFTP（单流 + seek 续传）
    Sftp,
}

impl TaskKind {
    pub fn as_str(self) -> &'static str {
        match self {
            TaskKind::Http => "http",
            TaskKind::Bt => "bt",
            TaskKind::Hls => "hls",
            TaskKind::Ftp => "ftp",
            TaskKind::Sftp => "sftp",
        }
    }
    /// 从字符串（浏览器传来的小写）解析，默认 Http
    pub fn parse(s: &str) -> Self {
        match s {
            "bt" => TaskKind::Bt,
            "hls" => TaskKind::Hls,
            "ftp" => TaskKind::Ftp,
            "sftp" => TaskKind::Sftp,
            _ => TaskKind::Http,
        }
    }
}

/// 下载任务
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Task {
    pub id: TaskId,
    pub url: String,
    /// 任务类型：http 多线程 / bt
    #[serde(default)]
    pub kind: TaskKind,
    /// 镜像地址列表（多源并行下载；与 url 同一文件的不同镜像站）
    #[serde(default)]
    pub mirrors: Vec<String>,
    /// 最终落盘文件名
    pub file_name: String,
    pub save_dir: String,
    /// 完整路径（save_dir + file_name 去重后结果）
    pub save_path: String,
    /// 总大小，未知为 None
    #[serde(default)]
    pub size: Option<u64>,
    #[serde(default)]
    pub downloaded: u64,
    pub state: TaskState,
    #[serde(default)]
    pub error: Option<String>,
    /// 错误的稳定标识（`http.not_found` / `disk.full` …），见 `crate::error`。
    /// `error` 是给人看的中文，`error_code` 才是给代码判断的。
    #[serde(default)]
    pub error_code: Option<String>,
    /// 自动重试是否有意义；`None` 表示当前没有错误。
    #[serde(default)]
    pub retryable: Option<bool>,
    /// 任务版本号：内存态每次被改动就 +1。
    ///
    /// UI 靠它解决「快照与事件并发」的乱序：启动时 `list_tasks` 拿到的是
    /// 某一刻的拷贝，若这期间已经有事件把任务推进到更新状态，
    /// 直接拿快照覆盖就会把界面打回旧状态（进度倒退、完成变回下载中）。
    /// UI 只接受版本号不小于当前值的快照，因此这里必须覆盖**所有**改状态的路径。
    #[serde(default)]
    pub rev: u64,
    #[serde(default)]
    pub connections: usize,
    #[serde(default)]
    pub segments: Vec<Segment>,
    #[serde(default)]
    pub supports_range: bool,
    #[serde(default)]
    pub etag: Option<String>,
    #[serde(default)]
    pub last_modified: Option<String>,
    #[serde(default)]
    pub content_type: Option<String>,
    #[serde(default)]
    pub referer: Option<String>,
    /// 自定义请求头仅驻留内存，通过加密凭据库管理。
    #[serde(default, skip_serializing)]
    pub headers: std::collections::HashMap<String, String>,
    #[serde(default)]
    pub cookie: Option<String>,
    /// 认证归属：Cookie / 令牌 / Basic 只允许发往与这个 origin（scheme+host+port）
    /// 一致的地址。`url` 可能是探测后的重定向终址，不能用来判定凭据归属；
    /// 为空时回退到 `url` 的 origin（兼容旧任务 JSON）。
    #[serde(default)]
    pub auth_origin: String,
    /// 探测阶段确认可用的 User-Agent（部分站点会拒绝浏览器 UA，续传需沿用）
    #[serde(default)]
    pub user_agent: Option<String>,
    /// 单任务限速（字节/秒），0 = 跟随全局
    #[serde(default)]
    pub speed_limit: u64,
    /// 定时开始时间戳（毫秒）
    #[serde(default)]
    pub scheduled_at: Option<i64>,
    #[serde(default)]
    pub created_at: i64,
    #[serde(default)]
    pub completed_at: Option<i64>,
    /// 实时速度（字节/秒），仅内存态
    #[serde(default)]
    pub speed: u64,
    /// BT：做种数（实时）
    #[serde(default)]
    pub peers: u32,
    /// BT：上传速度（字节/秒）
    #[serde(default)]
    pub upload_speed: u64,
    /// BT：info_hash（hex），用于关联 librqbit 会话中的种子
    #[serde(default)]
    pub bt_info_hash: Option<String>,
    /// 下载分类（分类名）
    #[serde(default)]
    pub category: Option<String>,
    /// HTTP Basic / FTP / SFTP 认证用户名
    #[serde(default)]
    pub username: Option<String>,
    /// 认证密码（本地存储）
    #[serde(default)]
    pub password: Option<String>,
    /// 周期性同步：完成后每 N 秒自动重新下载（0 = 关闭）
    #[serde(default)]
    pub interval_secs: u64,
    /// 断点可信锚：文件被删/截短/替换后，旧分片进度不得再被采信
    #[serde(default)]
    pub resume_anchor: Option<ResumeAnchor>,
    /// 上次把进度落盘（checkpoint）的时间，毫秒。
    ///
    /// 只用于诊断「断点有多旧」：它区分不了「这次没写进度」和「写了但没落盘」，
    /// 那要靠 worker 侧周期 `sync_data` 把字节真正刷到磁盘（见 run_task 的 checkpoint 分支）。
    #[serde(default)]
    pub checkpoint_at: Option<i64>,
}

impl Task {
    pub fn progress(&self) -> f64 {
        match self.size {
            Some(s) if s > 0 => (self.downloaded as f64 / s as f64).clamp(0.0, 1.0),
            _ => 0.0,
        }
    }
    /// 是否可续传（有分片信息）
    pub fn resumable(&self) -> bool {
        !self.segments.is_empty()
    }
}

/// 新任务参数
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AddTaskRequest {
    pub url: String,
    #[serde(default)]
    pub save_dir: Option<String>,
    #[serde(default)]
    pub file_name: Option<String>,
    #[serde(default)]
    pub connections: Option<usize>,
    #[serde(default)]
    pub speed_limit: Option<u64>,
    #[serde(default)]
    pub scheduled_at: Option<i64>,
    #[serde(default)]
    pub referer: Option<String>,
    #[serde(default)]
    pub cookie: Option<String>,
    /// 浏览器集成透传的自定义请求头
    #[serde(default)]
    pub headers: std::collections::HashMap<String, String>,
    /// 镜像地址（多源并行下载）
    #[serde(default)]
    pub mirrors: Vec<String>,
    /// 认证用户名（HTTP Basic / FTP / SFTP）
    #[serde(default)]
    pub username: Option<String>,
    /// 认证密码
    #[serde(default)]
    pub password: Option<String>,
    /// 周期性同步间隔（秒，0 = 一次性下载）
    #[serde(default)]
    pub interval_secs: u64,
    /// 指定分类名（不指定则自动归类）
    #[serde(default)]
    pub category: Option<String>,
}

/// 从 URL 中剥离 userinfo（user:pass@host）→ 返回 (剥离后的 URL, user, pass)
///
/// 用 `url::Url` 解析而不是字符串拼接：早期实现的 `format!("{}://{}", &url[..scheme_end+3], ..)`
/// 会切到「://」之后、再补一个「://」，得到 `https://://host/path` 这种非法地址。
/// 这里同时处理 percent encoding 与「只有用户名」「只有密码」「空凭据」等写法。
pub fn split_url_userinfo(url: &str) -> (String, Option<String>, Option<String>) {
    let Ok(mut parsed) = reqwest::Url::parse(url) else {
        return (url.to_string(), None, None);
    };
    let raw_user = parsed.username().to_string();
    let raw_pass = parsed.password().map(|s| s.to_string());
    if raw_user.is_empty() && raw_pass.is_none() {
        return (url.to_string(), None, None);
    }
    // 凭据里的 percent encoding 是给 URL 用的，真正做 Basic 认证时要还原成原文
    let decode = |s: &str| {
        percent_encoding::percent_decode_str(s)
            .decode_utf8_lossy()
            .to_string()
    };
    let user = decode(&raw_user);
    let pass = raw_pass.as_deref().map(decode);

    // 剥离 userinfo；失败（极少数 scheme 不支持）就原样返回，不冒险改地址
    if parsed.set_username("").is_err() || parsed.set_password(None).is_err() {
        return (url.to_string(), None, None);
    }
    let cleaned = parsed.to_string();
    (
        cleaned,
        if user.is_empty() { None } else { Some(user) },
        pass.filter(|p| !p.is_empty()),
    )
}

/// 引擎事件（推送给 UI / 订阅者）
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", content = "payload", rename_all = "camelCase")]
pub enum EngineEvent {
    TaskUpdated(Task),
    /// 轻量进度增量：只含会变化的字段，避免每个进度 tick 都重复传输
    /// URL / 镜像 / Cookie / 认证 / 文件名等静态信息（可占数 KB）。
    TaskProgress(Box<TaskProgress>),
    TaskRemoved(TaskId),
    SettingsUpdated(Settings),
    Notice(String),
    /// 整站抓取进度（开始 / 每页 / 收尾）。`finished = true` 表示这条之后
    /// 任务已从引擎的活动表里移除，UI 应从「正在抓取」列表里删掉它。
    GrabStatus(GrabStatus),
    /// 系统动作请求（如 "shutdown" / "sleep"），由宿主层执行
    SystemAction(String),
}

/// 整站抓取任务的状态快照。
///
/// 抓取是引擎侧的后台任务：切到别的页面、甚至关掉抓取页，任务仍在跑。
/// UI 靠「事件 + 一次性查询」两件事恢复视图：事件推增量，重新进入页面时
/// 用 `grab_jobs` 把当前活动任务拉一遍（错过的事件不会补发）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GrabStatus {
    pub id: String,
    pub url: String,
    /// 已完成的页面数
    pub done: u64,
    /// 计划抓取的页面上限（不是最终数量：实际可能更少）
    pub total: u32,
    pub finished: bool,
}

/// 列表分页的一页任务。
///
/// 历史任务可能有上万条，启动时把全部任务塞进一条 IPC 响应，实测 10000 条也有
/// 7.2MB（已去掉非活跃任务的分片）。这里改成按「当前筛选」分页：一页 80 条，
/// `total` 是同一个筛选条件下的总数，UI 用 `has_more` 判断还要不要继续拉。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskPage {
    pub items: Vec<Task>,
    /// 当前筛选条件下的总条数（不是全库）
    pub total: usize,
    pub has_more: bool,
}

/// 批量操作（暂停 / 继续 / 删除）。
///
/// 与单条命令共用同一套引擎方法，语义不另立一套：
/// `Pause` 会连 `Queued` 一起暂停（否则空出的并发槽立刻把排队任务拉起来），
/// `Resume` 对已完成任务是无操作，`Remove` 的 `delete_file` 决定是否删盘。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BatchOp {
    Pause,
    Resume,
    Remove,
}

/// 批量操作中单条的失败明细。
///
/// `code` 是稳定契约（`task.not_found` / `task.remove_failed` …），
/// `retryable` 告诉前端「值不值得把这条留在选中状态再点一次」。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BatchFailure {
    pub id: TaskId,
    pub code: String,
    pub message: String,
    pub retryable: bool,
}

/// 批量操作结果：成功 id 与失败明细分开。
///
/// 部分失败是常态（用户在别的窗口删了同一条、文件被播放器占用），
/// 所以批量命令本身不返回 Err —— 只有「整个动作非法」才走命令级错误。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BatchReport {
    pub ok: Vec<TaskId>,
    pub failed: Vec<BatchFailure>,
}

impl BatchReport {
    /// 失败里还有值得重试的项就返回它们，前端据此决定「重试失败项」按钮是否可用。
    pub fn retryable_ids(&self) -> Vec<TaskId> {
        self.failed
            .iter()
            .filter(|f| f.retryable)
            .map(|f| f.id.clone())
            .collect()
    }
}

/// 侧边栏计数与顶部总速度。
///
/// 分页之后 UI 手里只有当前页，不能再靠遍历本地数组算这些数字；由引擎一次遍历
/// 给出，载荷只有几十字节（不含任务本体）。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TaskCounts {
    pub all: usize,
    /// 下载中 + 探测中 + 排队（与「下载中」筛选一致）
    pub downloading: usize,
    pub completed: usize,
    pub paused: usize,
    pub error: usize,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TaskStats {
    pub counts: TaskCounts,
    /// 真正在传输（downloading / probing）的条数，不含排队
    pub active: usize,
    /// 活动任务速度之和（字节/秒）
    pub total_speed: u64,
}

/// 下载进度增量。只携带会随 tick 变化的字段，
/// UI 收到后按 id 合并进已有 Task，避免重复传输静态信息。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskProgress {
    pub id: TaskId,
    /// 与 `Task.rev` 同一套版本号，UI 用它丢弃倒序到达的旧增量
    #[serde(default)]
    pub rev: u64,
    pub state: TaskState,
    pub downloaded: u64,
    pub size: Option<u64>,
    pub speed: u64,
    pub peers: u32,
    pub upload_speed: u64,
    pub segments: Vec<Segment>,
    pub error: Option<String>,
    pub error_code: Option<String>,
    pub retryable: Option<bool>,
    pub completed_at: Option<i64>,
}

impl Task {
    /// 对外（HTTP API / 日志 / 分享）使用的脱敏副本。
    ///
    /// `cookie` 与 `password` 是给下载器自己用的凭据：接口返回完整 Task 会把它们
    /// 明文送到任何拿到 API token 的客户端（浏览器扩展面板、第三方脚本、日志），
    /// 一旦泄露就等于把用户账号交出去。这里只保留「有没有」的信息量。
    pub fn redacted(&self) -> Task {
        let mut t = self.clone();
        t.headers.clear();
        t.cookie = self.cookie.as_ref().map(|_| "***".to_string());
        t.password = self.password.as_ref().map(|_| "***".to_string());
        t
    }

    /// 推给桌面 IPC（webview）的副本：脱敏 + 去掉用不到的分片明细。
    ///
    /// 分片只在「下载中 / 探测中」用于画并行刻度线（`TaskCard` 的 `segment-ticks`），
    /// 已完成 / 暂停 / 错误 / 排队 / 定时任务，UI 一律不读 `segments`。
    /// 但每条任务带 16 个分片时，10000 条历史的一次 `list_tasks` 会多出约 8MB JSON，
    /// 启动和事件断流后的重同步都要为这份纯载荷买单。
    ///
    /// 恢复下载时引擎会先发一条 `Downloading` 的完整事件，分片随之回到 UI，
    /// 所以清空不会让进度刻度线缺失。
    pub fn for_ui(&self) -> Task {
        let mut t = self.redacted();
        if !matches!(self.state, TaskState::Downloading | TaskState::Probing) {
            t.segments.clear();
        }
        t
    }

    /// 生成进度增量快照（不含静态字段）
    pub fn progress_snapshot(&self) -> TaskProgress {
        TaskProgress {
            id: self.id.clone(),
            rev: self.rev,
            state: self.state,
            downloaded: self.downloaded,
            size: self.size,
            speed: self.speed,
            peers: self.peers,
            upload_speed: self.upload_speed,
            segments: self.segments.clone(),
            error: self.error.clone(),
            error_code: self.error_code.clone(),
            retryable: self.retryable,
            completed_at: self.completed_at,
        }
    }
}

impl Task {
    /// 清掉错误（以及随错误一起出现的 code/retryable），用于重试/状态回退。
    /// 单独改 `error = None` 会留下过期的 code，UI 就会在正常状态上显示旧错误码。
    pub fn clear_error(&mut self) {
        self.error = None;
        self.error_code = None;
        self.retryable = None;
    }

    /// 记录一个带分类的错误
    pub fn set_error(&mut self, err: &anyhow::Error) {
        let info = crate::error::classify(err);
        self.error = Some(format!("{err:#}"));
        self.error_code = Some(info.code.to_string());
        self.retryable = Some(info.retryable);
    }

    /// 只有一句人话、没有类型信息的错误（例如由外部字符串传入）
    pub fn set_error_message(&mut self, msg: impl Into<String>) {
        self.error = Some(msg.into());
        self.error_code = Some(crate::error::ErrorInfo::UNKNOWN.code.to_string());
        self.retryable = Some(false);
    }
}

/// 当前时间（毫秒）
pub fn now_ms() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// 按分类规则自动归类：先匹配扩展名，再匹配站点；都不命中返回 None
pub fn classify_category(file_name: &str, url: &str, categories: &[Category]) -> Option<String> {
    let ext = file_name
        .rsplit('.')
        .next()
        .filter(|e| e.len() < 12 && !e.contains('/'))
        .map(|e| e.to_lowercase())?;
    let url_lower = url.to_lowercase();
    for c in categories {
        if c.extensions.iter().any(|e| e.eq_ignore_ascii_case(&ext)) {
            return Some(c.name.clone());
        }
    }
    for c in categories {
        if let Some(p) = &c.site_pattern {
            if !p.trim().is_empty() && url_lower.contains(&p.to_lowercase()) {
                return Some(c.name.clone());
            }
        }
    }
    None
}

#[cfg(test)]
mod resume_anchor_tests {
    use super::ResumeAnchor;

    fn anchor(len: u64, created_ms: i64) -> ResumeAnchor {
        ResumeAnchor { len, created_ms }
    }

    /// 文件没动过 → 断点可信
    #[test]
    fn unchanged_file_still_matches() {
        assert!(anchor(100, 111).still_matches(&anchor(100, 111)));
        // 分片预分配可能把文件拉长
        assert!(anchor(100, 111).still_matches(&anchor(200, 111)));
    }

    /// 被截短 → 已写入的字节没了，断点必须作废
    #[test]
    fn truncated_file_is_rejected() {
        assert!(!anchor(100, 111).still_matches(&anchor(99, 111)));
        assert!(!anchor(100, 111).still_matches(&anchor(0, 111)));
    }

    /// 被删后重建：长度可能恰好相同，靠创建时间识别
    #[test]
    fn recreated_file_is_rejected() {
        assert!(!anchor(100, 111).still_matches(&anchor(100, 222)));
        // 平台不提供创建时间（0）时退化为只看长度
        assert!(anchor(100, 0).still_matches(&anchor(100, 222)));
    }
}

#[cfg(test)]
mod batch_report_tests {
    use super::{BatchFailure, BatchReport};

    fn fail(id: &str, retryable: bool) -> BatchFailure {
        BatchFailure {
            id: id.into(),
            code: "task.pause_failed".into(),
            message: "x".into(),
            retryable,
        }
    }

    /// 「重试失败项」只能拿到值得重试的 id：任务已被删除的那条重试也没用，
    /// 混进按钮里只会让用户再失败一次。
    #[test]
    fn retryable_ids_filters_hopeless_failures() {
        let report = BatchReport {
            ok: vec!["a".into()],
            failed: vec![fail("b", true), fail("c", false), fail("d", true)],
        };
        assert_eq!(report.retryable_ids(), vec!["b", "d"]);
    }

    #[test]
    fn empty_report_has_nothing_to_retry() {
        assert!(BatchReport::default().retryable_ids().is_empty());
        let only_final = BatchReport {
            ok: vec![],
            failed: vec![fail("x", false)],
        };
        assert!(only_final.retryable_ids().is_empty());
    }
}

#[cfg(test)]
mod url_userinfo_tests {
    use super::split_url_userinfo;

    #[test]
    fn strips_userinfo_without_duplicating_scheme() {
        let (u, user, pass) = split_url_userinfo("https://alice:s3cret@example.com/a.zip");
        assert_eq!(u, "https://example.com/a.zip");
        assert_eq!(user.as_deref(), Some("alice"));
        assert_eq!(pass.as_deref(), Some("s3cret"));
    }

    #[test]
    fn percent_encoded_credentials_are_decoded() {
        let (u, user, pass) = split_url_userinfo("https://u%40ser:p%3Ass@example.com/x");
        assert_eq!(u, "https://example.com/x");
        assert_eq!(user.as_deref(), Some("u@ser"));
        assert_eq!(pass.as_deref(), Some("p:ss"));
    }

    #[test]
    fn password_may_contain_at_sign() {
        let (u, user, pass) = split_url_userinfo("https://u:p@ss@example.com/x");
        assert_eq!(u, "https://example.com/x");
        assert_eq!(user.as_deref(), Some("u"));
        assert_eq!(pass.as_deref(), Some("p@ss"));
    }

    #[test]
    fn empty_or_missing_parts() {
        // 只有用户名
        let (u, user, pass) = split_url_userinfo("ftp://bob@example.com/f.bin");
        assert_eq!(u, "ftp://example.com/f.bin");
        assert_eq!(user.as_deref(), Some("bob"));
        assert!(pass.is_none());
        // 只有密码（用户名为空）
        let (u, user, pass) = split_url_userinfo("https://:pw@example.com/x");
        assert_eq!(u, "https://example.com/x");
        assert!(user.is_none());
        assert_eq!(pass.as_deref(), Some("pw"));
    }

    #[test]
    fn urls_without_userinfo_are_untouched() {
        for raw in [
            "https://example.com/a.zip",
            "https://example.com/a@b.zip?x=1@2",
            "http://127.0.0.1:8080/f",
            "not a url",
            "",
        ] {
            let (u, user, pass) = split_url_userinfo(raw);
            assert_eq!(u, raw, "{raw} 不应被改动");
            assert!(user.is_none() && pass.is_none(), "{raw} 不应解析出凭据");
        }
    }
}

#[cfg(test)]
mod redaction_tests {
    use super::{Task, TaskKind, TaskState};

    fn task_with_secrets() -> Task {
        Task {
            id: "id-1".into(),
            url: "https://example.com/f.bin".into(),
            kind: TaskKind::Http,
            mirrors: Vec::new(),
            file_name: "f.bin".into(),
            save_dir: "/tmp".into(),
            save_path: "/tmp/f.bin".into(),
            size: Some(10),
            downloaded: 0,
            state: TaskState::Paused,
            error: None,
            error_code: None,
            retryable: None,
            rev: 0,
            connections: 1,
            segments: Vec::new(),
            supports_range: true,
            etag: None,
            last_modified: None,
            content_type: None,
            referer: None,
            headers: std::collections::HashMap::new(),
            cookie: Some("SESSION=secret".into()),
            auth_origin: "https://example.com".into(),
            user_agent: None,
            speed_limit: 0,
            scheduled_at: None,
            created_at: 0,
            completed_at: None,
            speed: 0,
            peers: 0,
            upload_speed: 0,
            bt_info_hash: None,
            category: None,
            username: None,
            password: Some("hunter2".into()),
            interval_secs: 0,
            resume_anchor: None,
            checkpoint_at: None,
        }
    }

    /// API / IPC 用的副本必须把凭据换成掩码，只保留「有没有」这一层信息
    #[test]
    fn redacted_masks_credentials_but_keeps_presence() {
        let t = task_with_secrets();
        let r = t.redacted();
        assert_eq!(r.cookie.as_deref(), Some("***"));
        assert_eq!(r.password.as_deref(), Some("***"));
        // 原任务不受影响：脱敏必须是复制，不能就地改
        assert_eq!(t.cookie.as_deref(), Some("SESSION=secret"));
    }

    #[test]
    fn redacted_leaves_absent_credentials_absent() {
        let mut t = task_with_secrets();
        t.cookie = None;
        t.password = None;
        let r = t.redacted();
        assert!(r.cookie.is_none() && r.password.is_none());
    }
}

#[cfg(test)]
mod checkpoint_tests {
    use super::*;

    /// 旧版本写下的任务 JSON 没有 `checkpoint_at`：升级后必须还能读，
    /// 否则所有历史任务会在启动时集体解析失败（被当成空库）。
    #[test]
    fn task_json_without_checkpoint_still_parses() {
        let v = serde_json::json!({
            "id": "t1",
            "url": "https://e.com/f",
            "file_name": "f.bin",
            "save_dir": "/d",
            "save_path": "/d/f.bin",
            "state": "paused"
        });
        let t: Task = serde_json::from_value(v).expect("旧 JSON 应能反序列化");
        assert!(t.checkpoint_at.is_none());
    }

    #[test]
    fn checkpoint_roundtrips() {
        let v = serde_json::json!({
            "id": "t1",
            "url": "https://e.com/f",
            "file_name": "f.bin",
            "save_dir": "/d",
            "save_path": "/d/f.bin",
            "state": "downloading",
            "checkpoint_at": 1_700_000_000_000_i64
        });
        let t: Task = serde_json::from_value(v).unwrap();
        assert_eq!(t.checkpoint_at, Some(1_700_000_000_000));
        let back: Task = serde_json::from_str(&serde_json::to_string(&t).unwrap()).unwrap();
        assert_eq!(back.checkpoint_at, t.checkpoint_at);
    }
}

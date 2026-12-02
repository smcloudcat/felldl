//! Felldl 桌面/移动端壳层
//!
//! 职责：把 `felldl-core` 引擎包装成 Tauri 命令，把引擎事件转发给前端，
//! 并处理托盘、单实例、通知等平台相关能力。

use felldl_core::api;
use felldl_core::update::version_gt;
use felldl_core::{AddTaskRequest, Engine, EngineEvent, Settings, Task};
use ipc::IpcError;
use std::sync::Arc;
use tauri::{Emitter, Manager, State};

// 托盘与菜单是桌面专属 API，移动端不存在
#[cfg(not(any(target_os = "android", target_os = "ios")))]
use tauri::{
    menu::{Menu, MenuItem, PredefinedMenuItem},
    tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent},
    WindowEvent,
};

#[cfg(target_os = "android")]
mod android;
/// Tauri 命令的结构化错误（code + 人话 + 可重试）
mod ipc;
// 纯路径映射不带 cfg：桌面端也能跑它的单元测试
mod android_paths;
// APK 安装前的元数据校验（纯逻辑，桌面端可测）
mod apk_update;
// 「所有文件访问」三态（纯逻辑，桌面端可测）
mod storage_access;
// 安卓前台服务的启停（非安卓空操作，状态判断可单测）
mod foreground;
// 通知栏按钮 → 引擎的命令投递目录（解析/清空逻辑可单测）
mod native_cmd;
// 更新落地 helper（同一 exe 的隐藏子命令，main 里在 Tauri 初始化前分流）
pub mod update_helper;
// Linux/macOS：判断更新包能否原地替换（AppImage / 裸二进制）。
// 逻辑只用 std，所以 Windows 上也编译并跑单测——真正调用它的只有 Unix 分支。
#[cfg(not(any(target_os = "android", target_os = "ios")))]
#[cfg_attr(windows, allow(dead_code))]
mod unix_update;

struct AppState {
    engine: Arc<Engine>,
    api_port: parking_lot_stub::PortCell,
    /// 更新包下载单飞：两个窗口/连点同时触发时，后一个立刻返回 `update.busy`，
    /// 而不是两个请求写同一个 `.part` 互相截断。
    update_busy: std::sync::atomic::AtomicBool,
    /// 托盘是否创建成功。Linux 上缺少 appindicator 扩展时托盘建不出来，
    /// 这时「关闭窗口 → 隐藏到托盘」会把应用变成关不掉也找不到，
    /// 所以没有托盘时关闭窗口要按正常退出处理。
    tray_ok: std::sync::atomic::AtomicBool,
}

/// 已通过「清单验签 + 摘要校验」、等待安装的更新包。
///
/// 前端只拿到一次性 token，**不能传路径**：安装入口从这个表里取文件，
/// 因此不存在「前端给个路径就执行」的信任漏洞。
#[derive(Default)]
struct VerifiedUpdates(
    std::sync::Mutex<std::collections::HashMap<String, felldl_core::update::VerifiedUpdate>>,
);

impl VerifiedUpdates {
    fn insert(&self, update: felldl_core::update::VerifiedUpdate) -> String {
        let token = uuid::Uuid::new_v4().simple().to_string();
        if let Ok(mut map) = self.0.lock() {
            // 只保留最近一次：同一时刻只允许一个待安装更新，避免并发覆盖
            map.clear();
            map.insert(token.clone(), update);
        }
        token
    }

    fn take(&self, token: &str) -> Option<felldl_core::update::VerifiedUpdate> {
        self.0.lock().ok().and_then(|mut map| map.remove(token))
    }

    /// 把刚取出的更新按原 token 放回去。
    ///
    /// 安卓装包失败但属于「去授权就能好」时用：token 不变，前端不用重下几十 MB。
    #[cfg_attr(not(target_os = "android"), allow(dead_code))]
    fn restore(&self, token: &str, update: felldl_core::update::VerifiedUpdate) {
        if let Ok(mut map) = self.0.lock() {
            map.insert(token.to_string(), update);
        }
    }
}

/// 清单里的 platform 值
fn current_platform() -> &'static str {
    if cfg!(target_os = "windows") {
        "windows"
    } else if cfg!(target_os = "macos") {
        "macos"
    } else if cfg!(target_os = "android") {
        "android"
    } else {
        "linux"
    }
}

/// 清单里的 arch 值：与 `std::env::consts::ARCH` 保持一致（x86_64 / aarch64 …），
/// Android arm64 也是 `aarch64`，用 platform 区分平台即可。
fn current_arch() -> &'static str {
    std::env::consts::ARCH
}

/// 极简可变端口容器（避免为一个小需求引入额外依赖）
mod parking_lot_stub {
    use std::sync::atomic::{AtomicU16, Ordering};
    pub struct PortCell(AtomicU16);
    impl PortCell {
        pub fn new(p: u16) -> Self {
            Self(AtomicU16::new(p))
        }
        pub fn get(&self) -> u16 {
            self.0.load(Ordering::Relaxed)
        }
        #[allow(dead_code)]
        pub fn set(&self, p: u16) {
            self.0.store(p, Ordering::Relaxed);
        }
    }
}

fn data_dir(app: &tauri::AppHandle) -> std::path::PathBuf {
    app.path()
        .app_data_dir()
        .unwrap_or_else(|_| std::env::temp_dir().join("felldl"))
}

/// 更新包的存放目录。
///
/// **安卓必须放在 cache/ 下**：安装时要把它包成 `content://` URI 交给系统安装器，
/// 而 `android_paths::content_uri` 只映射 `files/` 与 `cache/` 两个根
/// （见 `res/xml/file_paths.xml`）。放在 data_dir 根目录（`/data/user/0/<pkg>/updates`）
/// 会拼不出 URI，真机上的表现是「更新包不在可共享目录内」，整条安装链路根本走不到。
/// 桌面端沿用 data_dir/updates（Windows helper 需要在进程退出后仍能读到它）。
fn update_dir(app: &tauri::AppHandle) -> std::path::PathBuf {
    #[cfg(target_os = "android")]
    {
        if let Ok(cache) = app.path().app_cache_dir() {
            return cache.join("updates");
        }
    }
    data_dir(app).join("updates")
}

/// 清掉上次留下的更新包（含未下完的 `.part`）。
///
/// 为什么可以无脑删：安装入口只认 `VerifiedUpdates` 里的内存 token，
/// 进程一退出 token 就没了，磁盘上的旧包再也不会被用到。
/// 安卓安装过程中本进程会被系统杀掉，能在启动时跑到这里，说明安装已结束或已被取消。
fn cleanup_update_cache(app: &tauri::AppHandle) {
    let freed = remove_files_in(&update_dir(app));
    if freed > 0 {
        log::info!(
            "[update] 已清理更新缓存 {:.1} MB",
            freed as f64 / 1024.0 / 1024.0
        );
    }
}

/// 删除目录下的普通文件，返回释放的字节数；子目录保留（不是我们创建的，不动）。
fn remove_files_in(dir: &std::path::Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let mut freed: u64 = 0;
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
        if std::fs::remove_file(&path).is_ok() {
            freed += size;
        }
    }
    freed
}

// ───────────────────────── 命令 ─────────────────────────

/// IPC 出口统一脱敏。
///
/// `Task` 里的 `cookie` / `password` 是下载器自己用的凭据。webview 只需要知道
/// 「有没有填」，不需要明文：明文一旦进了前端，就会出现在 devtools、错误上报、
/// 截图和任何 `JSON.stringify(task)` 里。真正的读取方是引擎和本地 HTTP API，
/// 两者各自动手从引擎拿（HTTP API 走 `redacted()`，这里走 `for_ui()`：
/// 额外去掉非活跃任务的分片明细，见 `Task::for_ui`）。
fn redact_tasks(tasks: Vec<Task>) -> Vec<Task> {
    tasks.into_iter().map(|t| t.for_ui()).collect()
}

/// 事件推送同样要脱敏：`TaskUpdated` 带完整 Task，`TaskProgress` 不带凭据。
fn redact_event(ev: &EngineEvent) -> EngineEvent {
    match ev {
        EngineEvent::TaskUpdated(t) => EngineEvent::TaskUpdated(t.for_ui()),
        other => other.clone(),
    }
}

/// 列表分页：默认 80 条一页。历史任务上万条时，一次传全量实测 7.2MB（去掉分片后），
/// 启动和断流重同步都要为它买单；分页后首屏只传一页。
#[tauri::command]
async fn list_tasks(
    state: State<'_, AppState>,
    filter: Option<String>,
    category: Option<String>,
    offset: Option<usize>,
    limit: Option<usize>,
) -> Result<felldl_core::TaskPage, String> {
    let page = state.engine.page(
        filter.as_deref().unwrap_or("all"),
        category.as_deref(),
        offset.unwrap_or(0),
        limit.unwrap_or(80),
    );
    Ok(felldl_core::TaskPage {
        items: redact_tasks(page.items),
        total: page.total,
        has_more: page.has_more,
    })
}

/// 侧边栏计数与总速度：分页后 UI 不能再遍历本地数组统计
#[tauri::command]
async fn task_stats(state: State<'_, AppState>) -> Result<felldl_core::TaskStats, String> {
    Ok(state.engine.stats())
}

#[tauri::command]
async fn get_settings(state: State<'_, AppState>) -> Result<Settings, String> {
    Ok(state.engine.settings())
}

#[tauri::command]
async fn add_task(state: State<'_, AppState>, req: AddTaskRequest) -> Result<String, String> {
    state.engine.add(req).await.map_err(|e| format!("{e:#}"))
}

#[tauri::command]
async fn add_tasks(
    state: State<'_, AppState>,
    reqs: Vec<AddTaskRequest>,
) -> Result<Vec<serde_json::Value>, String> {
    let mut out = Vec::new();
    for r in reqs {
        match state.engine.add(r).await {
            Ok(id) => out.push(serde_json::json!({ "id": id, "ok": true })),
            Err(e) => {
                out.push(serde_json::json!({ "id": "", "ok": false, "error": format!("{e:#}") }))
            }
        }
    }
    Ok(out)
}

#[tauri::command]
async fn pause_task(state: State<'_, AppState>, id: String) -> Result<(), String> {
    state.engine.pause(&id).await.map_err(|e| format!("{e:#}"))
}

#[tauri::command]
async fn resume_task(state: State<'_, AppState>, id: String) -> Result<(), String> {
    state.engine.resume(&id).await.map_err(|e| format!("{e:#}"))
}

/// 批量暂停 / 继续 / 删除。
///
/// 返回逐条明细而不是「第一个错误」：批量删除 30 条时，中间有一条文件被占用
/// 不应该让另外 29 条都不执行，也不该只给用户一句「操作失败」。
/// `action` 只接受三个固定值，其余一律 `batch.unknown_action`（不猜、不兜底）。
#[tauri::command]
async fn batch_tasks(
    state: State<'_, AppState>,
    action: String,
    ids: Vec<String>,
    delete_file: Option<bool>,
) -> Result<felldl_core::BatchReport, IpcError> {
    let op = match action.as_str() {
        "pause" => felldl_core::BatchOp::Pause,
        "resume" | "retry" => felldl_core::BatchOp::Resume,
        "remove" => felldl_core::BatchOp::Remove,
        other => {
            return Err(IpcError::new(
                "batch.unknown_action",
                format!("未知的批量操作：{other}"),
            ))
        }
    };
    Ok(state
        .engine
        .batch(op, &ids, delete_file.unwrap_or(false))
        .await)
}

#[tauri::command]
async fn remove_task(
    state: State<'_, AppState>,
    id: String,
    delete_file: bool,
) -> Result<(), String> {
    state
        .engine
        .cancel(&id, delete_file)
        .await
        .map_err(|e| format!("{e:#}"))
}

#[tauri::command]
async fn clear_completed(state: State<'_, AppState>) -> Result<(), String> {
    state.engine.clear_completed().await;
    Ok(())
}

#[tauri::command]
async fn pause_all(state: State<'_, AppState>) -> Result<(), String> {
    for t in state.engine.snapshot() {
        if t.state.is_active() {
            let _ = state.engine.pause(&t.id).await;
        }
    }
    Ok(())
}

#[tauri::command]
async fn resume_all(state: State<'_, AppState>) -> Result<(), String> {
    for t in state.engine.snapshot() {
        if matches!(
            t.state,
            felldl_core::TaskState::Paused | felldl_core::TaskState::Error
        ) {
            let _ = state.engine.resume(&t.id).await;
        }
    }
    Ok(())
}

#[tauri::command]
async fn set_task_speed_limit(
    state: State<'_, AppState>,
    id: String,
    limit: u64,
) -> Result<(), String> {
    state
        .engine
        .set_task_speed_limit(&id, limit)
        .map_err(|e| format!("{e:#}"))
}

#[tauri::command]
async fn update_settings(
    state: State<'_, AppState>,
    settings: Settings,
) -> Result<Settings, String> {
    state
        .engine
        .update_settings(settings)
        .map_err(|e| format!("{e:#}"))?;
    Ok(state.engine.settings())
}

/// 用指定 DNS 服务器解析域名（设置页「测试」按钮）
///
/// `servers` 支持 IP、`tcp://` 与 DoH 地址（`https://.../dns-query`）；
/// `proxy` / `bind_ip` 用于让 DoH 请求与实际下载走同一条出口。
#[tauri::command]
async fn test_dns(
    servers: String,
    host: String,
    proxy: Option<String>,
    bind_ip: Option<String>,
) -> Result<Vec<String>, String> {
    let parsed = felldl_core::dns::parse_servers(&servers).map_err(|e| format!("{e:#}"))?;
    let host = host.trim();
    if host.is_empty() {
        return Err("请输入要解析的域名".into());
    }
    let bind = bind_ip
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .and_then(|s| s.parse::<std::net::IpAddr>().ok());
    let resolver = felldl_core::dns::HickoryDns::with_network(&parsed, proxy, bind)
        .map_err(|e| format!("{e:#}"))?;
    let ips = resolver.lookup(host).await.map_err(|e| format!("{e:#}"))?;
    if ips.is_empty() {
        return Err("DNS 未返回任何地址".into());
    }
    Ok(ips.iter().map(|ip| ip.to_string()).collect())
}

#[tauri::command]
fn app_version() -> String {
    env!("CARGO_PKG_VERSION").to_string()
}

// ───────────────────────── 开发者 / 日志 ─────────────────────────

/// 日志与崩溃文件的状态快照（设置页「开发者」面板）
#[tauri::command]
fn dev_status(state: State<'_, AppState>) -> felldl_core::logging::LogStatus {
    let s = state.engine.settings();
    felldl_core::logging::status(s.dev_mode, &s.log_level)
}

/// 最近若干行日志（来自内存缓冲，进程重启即清空）
#[tauri::command]
fn dev_tail(limit: Option<usize>) -> Vec<String> {
    felldl_core::logging::tail(limit.unwrap_or(200).clamp(1, 400))
}

/// 读取某个日志 / 崩溃文件的尾部
#[tauri::command]
fn dev_read_log(name: String, max_bytes: Option<u64>) -> Result<String, String> {
    felldl_core::logging::read(&name, max_bytes.unwrap_or(felldl_core::logging::READ_LIMIT))
        .map_err(|e| format!("{e:#}"))
}

/// 清空全部日志与崩溃文件，返回删除数量
#[tauri::command]
fn dev_clear_logs() -> Result<usize, String> {
    felldl_core::logging::clear().map_err(|e| format!("{e:#}"))
}

/// 打开日志目录（桌面端；安卓没有文件管理器入口，返回路径即可）
#[tauri::command]
async fn dev_open_log_dir(app: tauri::AppHandle) -> Result<String, String> {
    let Some(dir) = felldl_core::logging::dir() else {
        return Err("日志目录未初始化".into());
    };
    std::fs::create_dir_all(&dir).ok();
    #[cfg(not(target_os = "android"))]
    {
        reveal_path(&app, &dir.to_string_lossy())?;
    }
    let _ = &app;
    Ok(dir.display().to_string())
}

/// 导出诊断包（纯文本，含环境信息、最近日志与各日志/崩溃文件尾部）
///
/// 安卓的日志目录在应用私有空间里，用户拿不到，所以默认写到下载目录，
/// 方便直接通过文件管理器取出并附到反馈里。
#[tauri::command]
fn dev_export_bundle(state: State<'_, AppState>) -> Result<String, String> {
    let s = state.engine.settings();
    let extra: Vec<(&str, String)> = vec![
        (
            "开发模式",
            if s.dev_mode {
                "开".into()
            } else {
                "关".into()
            },
        ),
        ("DNS 模式", s.dns_mode.clone()),
        ("代理", s.proxy.to_url().unwrap_or_else(|| "未启用".into())),
        ("同时下载任务数", s.max_concurrent_tasks.to_string()),
        ("默认连接数", s.default_connections.to_string()),
        ("API 端口", s.api_port.to_string()),
    ];
    let text = felldl_core::logging::bundle_text(&extra);
    let stamp = felldl_core::logging::iso_now()
        .replace([':', '-'], "")
        .replace('T', "-")
        .trim_end_matches('Z')
        .to_string();
    let name = format!("felldl-diagnostics-{stamp}.txt");
    // 下载目录可能不存在或被清理，失败了退回日志目录
    let mut target = std::path::PathBuf::from(&s.download_dir).join(&name);
    if std::fs::create_dir_all(target.parent().unwrap_or(std::path::Path::new("."))).is_err()
        || std::fs::write(&target, &text).is_err()
    {
        let Some(dir) = felldl_core::logging::dir() else {
            return Err("无法写入诊断文件".into());
        };
        target = dir.join(&name);
        std::fs::write(&target, &text).map_err(|e| format!("写入诊断文件失败: {e}"))?;
    }
    Ok(target.display().to_string())
}

/// 前端错误上报（window.onerror / 未处理的 Promise 拒绝等）
///
/// 只在开发模式或 error 级别时落盘；连续重复的同一句话只记第一条，
/// 避免某个循环报错把日志刷满。
#[tauri::command]
fn dev_log(level: String, message: String, source: Option<String>) {
    use std::sync::atomic::{AtomicU64, Ordering};
    static LAST: std::sync::Mutex<Option<(String, u64)>> = std::sync::Mutex::new(None);
    static COUNT: AtomicU64 = AtomicU64::new(0);

    let msg = message.trim();
    if msg.is_empty() {
        return;
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    // 同一句话 10 秒内只留一条，但把被折叠的次数补在末尾
    if let Ok(mut last) = LAST.lock() {
        if let Some((prev, at)) = last.as_ref() {
            if prev == msg && now.saturating_sub(*at) < 10 {
                let n = COUNT.fetch_add(1, Ordering::Relaxed) + 1;
                if n % 20 == 1 {
                    log::warn!("[web] 重复错误已出现 {} 次，最近一条：{}", n, msg);
                }
                return;
            }
        }
        *last = Some((msg.to_string(), now));
        COUNT.store(0, Ordering::Relaxed);
    }
    let src = source.as_deref().unwrap_or("webview");
    match level.to_ascii_lowercase().as_str() {
        "error" => log::error!("[web] {src}: {msg}"),
        "warn" | "warning" => log::warn!("[web] {src}: {msg}"),
        "debug" => log::debug!("[web] {src}: {msg}"),
        _ => log::info!("[web] {src}: {msg}"),
    }
}

#[tauri::command]
async fn get_api_info(state: State<'_, AppState>) -> Result<serde_json::Value, String> {
    let s = state.engine.settings();
    Ok(serde_json::json!({
        "port": state.api_port.get(),
        "token": s.api_token,
        "running": s.api_enabled,
    }))
}

#[tauri::command]
async fn open_file(app: tauri::AppHandle, path: String) -> Result<(), String> {
    // 安卓：file:// 会被系统拒绝，必须走 FileProvider 的 content://
    #[cfg(target_os = "android")]
    {
        return android::open_file(&app, &path);
    }
    #[cfg(not(target_os = "android"))]
    {
        open_path(&app, &path)
    }
}

/// 安卓「所有文件访问」状态：`granted` / `denied` / `na`；其它平台恒为 `granted`
///
/// 不返回布尔的原因：这个权限是 API 30 才有的，minSdk 24。`na` 表示系统根本没有这个开关，
/// 前端据此不显示授权按钮、也不报「缺少权限」，只用目录可写性判断。
#[tauri::command]
async fn all_files_access(app: tauri::AppHandle) -> Result<String, String> {
    #[cfg(target_os = "android")]
    {
        return android::all_files_access(&app).map(|s| s.as_str().to_string());
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = app;
        Ok(storage_access::AllFiles::Granted.as_str().to_string())
    }
}

/// 打开「所有文件访问」授权页；API 30 以下无事可做（返回 `na`）
#[tauri::command]
async fn request_all_files_access(app: tauri::AppHandle) -> Result<String, String> {
    #[cfg(target_os = "android")]
    {
        return android::request_all_files_access(&app).map(|s| s.as_str().to_string());
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = app;
        Ok(storage_access::AllFiles::Granted.as_str().to_string())
    }
}

/// 安卓「安装未知应用」授权状态；其它平台恒为 true
///
/// 安卓上查询失败（JNI 异常 / 辅助类缺失）一律按「未授权」返回：
/// 前端据此展示一条可操作的引导，而不是把 `Java exception was thrown` 抛给用户。
#[tauri::command]
async fn can_install_packages(app: tauri::AppHandle) -> Result<bool, IpcError> {
    #[cfg(target_os = "android")]
    {
        return Ok(android::install_permission(&app).unwrap_or(false));
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = app;
        Ok(true)
    }
}

/// 打开「安装未知应用」授权页（仅安卓有意义）
#[tauri::command]
async fn open_install_permission_settings(app: tauri::AppHandle) -> Result<(), IpcError> {
    #[cfg(target_os = "android")]
    {
        let pkg = app.config().identifier.clone();
        return android::open_install_settings(&app, &pkg)
            .map_err(|e| IpcError::from_coded(e, "install.unavailable"));
    }
    #[cfg(not(target_os = "android"))]
    {
        let _ = app;
        Err(IpcError::new(
            "install.not_needed",
            "当前平台不需要安装授权",
        ))
    }
}

/// 目录是否可写（安卓改下载目录前先自检，免得任务全部失败）
#[tauri::command]
fn dir_writable(path: String) -> Result<bool, String> {
    let p = std::path::Path::new(path.trim());
    if p.as_os_str().is_empty() {
        return Ok(false);
    }
    let created = std::fs::create_dir_all(p).is_ok();
    if !created && !p.is_dir() {
        return Ok(false);
    }
    let probe = p.join(format!(".felldl-probe-{}", std::process::id()));
    match std::fs::write(&probe, b"ok") {
        Ok(()) => {
            let _ = std::fs::remove_file(&probe);
            Ok(true)
        }
        Err(_) => Ok(false),
    }
}

// ───────────────────────── 检查更新 ─────────────────────────

const UPDATE_RELEASE_API: &str =
    "https://api.github.com/repos/smcloudcat/felldl/releases?per_page=10";
/// 备用来源：Release 的 Atom 订阅。走 github.com 普通页面，
/// 不受 API「未登录每小时 60 次」的限制，限流时用它兜底。
const UPDATE_ATOM: &str = "https://github.com/smcloudcat/felldl/releases.atom";
/// 成功结果的缓存有效期：这段时间内重复点击 / 重启都用缓存，不再请求网络
const UPDATE_FRESH_SECS: u64 = 600;
/// 被限流或断网时，允许退回使用的最旧缓存（24 小时）
const UPDATE_STALE_SECS: u64 = 86_400;

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone)]
pub struct UpdateAsset {
    pub name: String,
    pub download_url: String,
    pub size: u64,
}

#[derive(Debug, serde::Serialize, serde::Deserialize, Clone)]
pub struct UpdateInfo {
    pub current_version: String,
    pub latest_version: String,
    pub has_update: bool,
    pub release_url: String,
    pub notes: String,
    pub published_at: String,
    pub assets: Vec<UpdateAsset>,
    /// 非空表示这次结果不是「刚查到的」：来自缓存或降级来源
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// 检查结果缓存（含 ETag；带 If-None-Match 的 304 不消耗配额）
#[derive(Default, serde::Serialize, serde::Deserialize)]
struct UpdateCache {
    #[serde(default)]
    checked_at: u64,
    #[serde(default)]
    etag: Option<String>,
    #[serde(default)]
    info: Option<UpdateInfo>,
    /// 写缓存时的应用版本。升级后版本号变化 → 整份缓存作废，
    /// 否则会拿旧版本算出来的 has_update / current_version 给用户看。
    #[serde(default)]
    app_version: String,
}

/// 用当前真实版本刷新一份可能来自缓存的检查结果
fn refresh_info(mut info: UpdateInfo) -> UpdateInfo {
    let current = env!("CARGO_PKG_VERSION").to_string();
    info.has_update = version_gt(&info.latest_version, &current);
    info.current_version = current;
    info
}

enum ApiOutcome {
    /// 有更新内容（带 ETag）
    Fresh {
        info: UpdateInfo,
        etag: Option<String>,
    },
    /// 304：内容没变，沿用缓存
    NotModified,
    /// 有响应但没有可用的正式版本
    Empty,
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn update_cache_path(app: &tauri::AppHandle) -> std::path::PathBuf {
    data_dir(app).join("update-cache.json")
}

fn load_cache(path: &std::path::Path) -> UpdateCache {
    let cache: UpdateCache = std::fs::read_to_string(path)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default();
    // 版本升级后旧缓存里的 latest/current 判断已经过期（会出现「更新完还显示旧版本」）
    if !cache.app_version.is_empty() && cache.app_version != env!("CARGO_PKG_VERSION") {
        return UpdateCache::default();
    }
    cache
}

fn save_cache(path: &std::path::Path, cache: &UpdateCache) {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(text) = serde_json::to_string(cache) {
        let _ = std::fs::write(path, text);
    }
}

/// 把 GitHub Release JSON 转成前端用的结构
fn build_info(rel: &serde_json::Value) -> UpdateInfo {
    // 去掉 tag 常见的 v 前缀，展示时统一为 vX.Y.Z 由前端拼
    let latest = rel["tag_name"]
        .as_str()
        .unwrap_or("")
        .trim()
        .trim_start_matches('v')
        .to_string();
    let current = env!("CARGO_PKG_VERSION").to_string();
    let assets = rel["assets"]
        .as_array()
        .map(|arr| {
            arr.iter()
                .map(|a| UpdateAsset {
                    name: a["name"].as_str().unwrap_or("").to_string(),
                    download_url: a["browser_download_url"].as_str().unwrap_or("").to_string(),
                    size: a["size"].as_u64().unwrap_or(0),
                })
                .collect()
        })
        .unwrap_or_default();

    UpdateInfo {
        has_update: version_gt(&latest, &current),
        current_version: current,
        latest_version: latest,
        release_url: rel["html_url"].as_str().unwrap_or("").to_string(),
        notes: rel["body"].as_str().unwrap_or("").to_string(),
        published_at: rel["published_at"].as_str().unwrap_or("").to_string(),
        assets,
        note: None,
    }
}

fn header_u64(resp: &reqwest::Response, name: &str) -> Option<u64> {
    resp.headers()
        .get(name)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse().ok())
}

async fn fetch_api(client: &reqwest::Client, etag: Option<&str>) -> Result<ApiOutcome, String> {
    let mut rb = client
        .get(UPDATE_RELEASE_API)
        .timeout(std::time::Duration::from_secs(8))
        .header("Accept", "application/vnd.github+json")
        .header("X-GitHub-Api-Version", "2022-11-28");
    if let Some(e) = etag {
        rb = rb.header("If-None-Match", e);
    }
    let resp = rb.send().await.map_err(|e| format!("网络请求失败: {e}"))?;
    let st = resp.status();

    // 私有仓库的 releases 匿名访问会 404，给出明确提示而不是笼统报错
    if st == reqwest::StatusCode::NOT_FOUND {
        return Err("无法读取发布信息（仓库可能为私有，或还没有发布任何 Release）".into());
    }
    if st == reqwest::StatusCode::FORBIDDEN || st == reqwest::StatusCode::TOO_MANY_REQUESTS {
        let remain = header_u64(&resp, "x-ratelimit-remaining").unwrap_or(0);
        let wait_min = header_u64(&resp, "x-ratelimit-reset")
            .map(|r| (r.saturating_sub(now_secs()) + 59) / 60)
            .unwrap_or(0);
        return Err(if wait_min > 0 {
            format!("GitHub API 请求超限（剩余 {remain} 次，约 {wait_min} 分钟后恢复）")
        } else {
            format!("GitHub API 请求超限（剩余 {remain} 次）")
        });
    }
    if st == reqwest::StatusCode::NOT_MODIFIED {
        return Ok(ApiOutcome::NotModified);
    }
    if !st.is_success() {
        return Err(format!("GitHub 返回错误: HTTP {}", st.as_u16()));
    }

    let etag = resp
        .headers()
        .get("etag")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());
    let body: serde_json::Value = resp
        .json()
        .await
        .map_err(|e| format!("解析 GitHub 响应失败: {e}"))?;

    // 从列表中挑最新的非草稿、非预发布版本（比 releases/latest 缓存更友好）
    let rel = body.as_array().and_then(|arr| {
        arr.iter().find(|r| {
            !r["draft"].as_bool().unwrap_or(false) && !r["prerelease"].as_bool().unwrap_or(false)
        })
    });
    match rel {
        Some(rel) => Ok(ApiOutcome::Fresh {
            info: build_info(rel),
            etag,
        }),
        None => Ok(ApiOutcome::Empty),
    }
}

fn between<'a>(s: &'a str, open: &str, close: &str) -> Option<&'a str> {
    let start = s.find(open)? + open.len();
    let end = s[start..].find(close)? + start;
    Some(&s[start..end])
}

fn unescape_xml(s: &str) -> String {
    s.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&amp;", "&")
}

/// Atom 兜底：只取标签名 / 发布时间 / Release 页面地址（没有 asset 列表）
async fn fetch_atom(client: &reqwest::Client) -> Result<UpdateInfo, String> {
    let resp = client
        .get(UPDATE_ATOM)
        .timeout(std::time::Duration::from_secs(6))
        .header(
            "Accept",
            "application/atom+xml, application/xml;q=0.9, */*;q=0.5",
        )
        .send()
        .await
        .map_err(|e| format!("Releases 订阅请求失败: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("Releases 订阅返回 HTTP {}", resp.status().as_u16()));
    }
    let text = resp
        .text()
        .await
        .map_err(|e| format!("读取 Releases 订阅失败: {e}"))?;
    parse_atom(&text)
}

/// 解析 Releases Atom 订阅（单独拆出来便于测试）
fn parse_atom(text: &str) -> Result<UpdateInfo, String> {
    // 订阅可能以预发布开头；继续查找首个合法稳定版本。
    if !text.contains("<entry>") {
        return Err("Releases 订阅里没有条目".to_string());
    }
    let (entry, latest) = text
        .split("<entry>")
        .skip(1)
        .filter_map(|entry| {
            let entry = entry.split("</entry>").next()?;
            let title = unescape_xml(between(entry, "<title>", "</title>")?.trim());
            let latest = title.strip_prefix(['v', 'V']).unwrap_or(&title);
            let parsed = semver::Version::parse(latest).ok()?;
            parsed.pre.is_empty().then(|| (entry, latest.to_string()))
        })
        .next()
        .ok_or_else(|| "Releases 订阅里没有合法的稳定版本".to_string())?;
    let url = entry
        .split("href=\"")
        .nth(1)
        .and_then(|s| s.split('"').next())
        .filter(|s| s.contains("/releases/tag/"))
        .unwrap_or("https://github.com/smcloudcat/felldl/releases")
        .to_string();
    let published = between(entry, "<updated>", "</updated>")
        .unwrap_or("")
        .to_string();
    let current = env!("CARGO_PKG_VERSION").to_string();

    Ok(UpdateInfo {
        has_update: version_gt(&latest, &current),
        current_version: current,
        latest_version: latest,
        release_url: url,
        notes: String::new(),
        published_at: published,
        assets: Vec::new(),
        note: None,
    })
}

/// 最低一级兜底：仓库根目录的 version.json（随发布更新）
/// 走 raw.githubusercontent / jsDelivr CDN，不经过 GitHub API，不受匿名配额限制
const UPDATE_VERSION_JSON: [&str; 3] = [
    // jsDelivr 国内基本秒回；分支缓存最长约 12 小时，作为最低优先级兜底可以接受
    "https://cdn.jsdelivr.net/gh/smcloudcat/felldl@master/version.json",
    // 公共加速镜像：已经是「前缀型」代理，内容与 raw 一致
    "https://ghfast.top/https://raw.githubusercontent.com/smcloudcat/felldl/master/version.json",
    // raw 内容最新，但国内时通常连不上，所以排在后面并给更短超时
    "https://raw.githubusercontent.com/smcloudcat/felldl/master/version.json",
];

/// 签名更新清单（与 version.json 同一仓库、同一 CDN 策略）。
/// 清单由离线私钥签名，应用只内置公钥——发布源被篡改也装不上。
const UPDATE_MANIFEST_JSON: [&str; 3] = [
    "https://cdn.jsdelivr.net/gh/smcloudcat/felldl@master/update-manifest.json",
    "https://ghfast.top/https://raw.githubusercontent.com/smcloudcat/felldl/master/update-manifest.json",
    "https://raw.githubusercontent.com/smcloudcat/felldl/master/update-manifest.json",
];

async fn fetch_version_json(client: &reqwest::Client) -> Result<UpdateInfo, String> {
    let mut last_err = String::from("version.json 源均不可用");
    for url in UPDATE_VERSION_JSON {
        let resp = match client
            .get(url)
            .timeout(std::time::Duration::from_secs(4))
            .send()
            .await
        {
            Ok(r) => r,
            Err(e) => {
                last_err = format!("{url} 请求失败: {e}");
                continue;
            }
        };
        if !resp.status().is_success() {
            last_err = format!("{url} 返回 HTTP {}", resp.status().as_u16());
            continue;
        }
        let body: serde_json::Value = match resp.json().await {
            Ok(v) => v,
            Err(e) => {
                last_err = format!("{url} 解析失败: {e}");
                continue;
            }
        };
        match info_from_version_json(&body) {
            Ok(info) => return Ok(info),
            Err(e) => last_err = format!("{url}: {e}"),
        }
    }
    Err(last_err)
}

/// version.json → UpdateInfo（缺字段时给出可读错误）
fn info_from_version_json(body: &serde_json::Value) -> Result<UpdateInfo, String> {
    let ver = body["version"]
        .as_str()
        .unwrap_or("")
        .trim()
        .trim_start_matches('v')
        .to_string();
    if ver.is_empty() {
        return Err("缺少 version 字段".into());
    }
    let current = env!("CARGO_PKG_VERSION").to_string();
    Ok(UpdateInfo {
        has_update: version_gt(&ver, &current),
        current_version: current,
        latest_version: ver.clone(),
        release_url: body["release_url"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string())
            .unwrap_or_else(|| format!("https://github.com/smcloudcat/felldl/releases/tag/v{ver}")),
        notes: body["notes"].as_str().unwrap_or("").to_string(),
        published_at: body["published_at"].as_str().unwrap_or("").to_string(),
        assets: Vec::new(),
        note: None,
    })
}

/// 检查更新
///
/// 顺序：本地缓存（10 分钟内）→ GitHub API（带 ETag，304 不耗配额）
/// → Releases Atom 订阅（不受 API 限流影响）→ 24 小时内的旧缓存 → 报错。
#[tauri::command]
async fn check_update(app: tauri::AppHandle, force: Option<bool>) -> Result<UpdateInfo, String> {
    let path = update_cache_path(&app);
    let mut cache = load_cache(&path);
    let now = now_secs();

    // ① 新鲜缓存直接返回，避免连点把匿名配额烧光
    if !force.unwrap_or(false) {
        if let Some(info) = cache.info.clone() {
            if now.saturating_sub(cache.checked_at) < UPDATE_FRESH_SECS {
                return Ok(refresh_info(info));
            }
        }
    }

    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(12))
        .user_agent("felldl-updater")
        .build()
        .map_err(|e| e.to_string())?;

    let api_err = match fetch_api(&client, cache.etag.clone().as_deref()).await {
        // ② 304：内容没变，刷新时间戳即可
        Ok(ApiOutcome::NotModified) => {
            if let Some(info) = cache.info.clone() {
                cache.checked_at = now;
                cache.app_version = env!("CARGO_PKG_VERSION").into();
                save_cache(&path, &cache);
                return Ok(refresh_info(info));
            }
            "GitHub 返回 304，但本地没有可用缓存".to_string()
        }
        Ok(ApiOutcome::Fresh { info, etag }) => {
            let out = info.clone();
            cache = UpdateCache {
                checked_at: now,
                etag,
                info: Some(info),
                app_version: env!("CARGO_PKG_VERSION").into(),
            };
            save_cache(&path, &cache);
            return Ok(out);
        }
        Ok(ApiOutcome::Empty) => return Err("还没有可用的正式版本".into()),
        Err(e) => e,
    };

    // ③④ API 不可用时并行试两条兜底：
    //   · Releases Atom 订阅（github.com 普通页面，不受 API 限额）
    //   · 仓库里的 version.json（jsDelivr / raw CDN，不经过 GitHub API）
    // 并行跑，最坏等待从「相加」变成「取最长」，用户少等一半时间。
    let (atom_res, json_res) = tokio::join!(fetch_atom(&client), fetch_version_json(&client));

    let atom_err = match atom_res {
        Ok(mut info) => {
            info.note =
                Some("GitHub API 请求受限，已改用 Releases 订阅获取（信息略有延迟）".into());
            cache.checked_at = now;
            info = refresh_info(info);
            cache.info = Some(info.clone());
            cache.app_version = env!("CARGO_PKG_VERSION").into();
            save_cache(&path, &cache);
            return Ok(info);
        }
        Err(e) => e,
    };
    let json_err = match json_res {
        Ok(mut info) => {
            info.note = Some("GitHub 接口不可用，已改用 version.json 源获取".into());
            cache.checked_at = now;
            info = refresh_info(info);
            cache.info = Some(info.clone());
            cache.app_version = env!("CARGO_PKG_VERSION").into();
            save_cache(&path, &cache);
            return Ok(info);
        }
        Err(e) => e,
    };

    // ⑤ 全都不行：24 小时内的旧结果先顶上，至少让用户知道有没有新版本
    if let Some(info) = cache.info.clone() {
        let age = now.saturating_sub(cache.checked_at);
        if age < UPDATE_STALE_SECS {
            let mut info = refresh_info(info);
            info.note = Some(format!(
                "GitHub 暂时不可访问，以下是 {} 分钟前的检查结果",
                age / 60
            ));
            return Ok(info);
        }
    }
    Err(format!("{api_err}；{atom_err}；{json_err}"))
}

/// 用系统默认方式打开链接（桌面浏览器 / 移动端外部浏览器）
#[tauri::command]
async fn open_url(app: tauri::AppHandle, url: String) -> Result<(), String> {
    // 只放行 http(s)，避免被当成本地协议跳转
    if !url.starts_with("http://") && !url.starts_with("https://") {
        return Err("仅支持 http/https 链接".into());
    }
    use tauri_plugin_opener::OpenerExt;
    app.opener()
        .open_url(url, None::<&str>)
        .map_err(|e| e.to_string())
}

#[cfg(test)]
#[path = "artifact_download_tests.rs"]
mod artifact_download_tests;

#[cfg(test)]
mod update_tests {
    use super::{
        info_from_version_json, load_cache, parse_atom, save_cache, version_gt, UpdateCache,
    };

    #[test]
    fn version_compare_basic() {
        assert!(version_gt("v0.2.0", "0.1.0"));
        assert!(version_gt("0.1.1", "0.1.0"));
        assert!(version_gt("1.0.0", "0.9.9"));
        assert!(!version_gt("0.1.0", "v0.1.0"));
        assert!(!version_gt("0.1.0", "0.1.1"));
        assert!(!version_gt("0.1", "0.1.0")); // 非法 SemVer，保守拒绝更新
    }

    /// SemVer 版本比较不接受缺少 patch 的旧式版本。
    #[test]
    fn invalid_versions_are_rejected() {
        assert!(!version_gt("1.0", "0.9.9"));
        assert!(!version_gt("garbage", "0.1.0"));
    }

    /// Atom 兜底解析：取第一条 entry 的版本、时间与 Release 页面
    #[test]
    fn atom_feed_parsing() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<feed xmlns="http://www.w3.org/2005/Atom">
  <title>Release notes from felldl</title>
  <entry>
    <id>tag:github.com,2008:Repository/1/v1.0.0-rc.1</id>
    <updated>2026-11-26T04:20:00Z</updated>
    <link rel="alternate" type="text/html" href="https://github.com/smcloudcat/felldl/releases/tag/v1.0.0-rc.1"/>
    <title>v1.0.0-rc.1</title>
  </entry>
  <entry>
    <id>tag:github.com,2008:Repository/1/v9.9.9</id>
    <updated>2026-11-25T04:20:00Z</updated>
    <link rel="alternate" type="text/html" href="https://github.com/smcloudcat/felldl/releases/tag/v9.9.9"/>
    <title>v9.9.9</title>
  </entry>
  <entry>
    <id>tag:github.com,2008:Repository/1/v0.0.1</id>
    <updated>2024-01-01T00:00:00Z</updated>
    <link rel="alternate" type="text/html" href="https://github.com/smcloudcat/felldl/releases/tag/v0.0.1"/>
    <title>v0.0.1</title>
  </entry>
</feed>"#;
        let info = parse_atom(xml).expect("应能解析");
        assert_eq!(info.latest_version, "9.9.9");
        assert!(info.has_update, "9.9.9 应比当前版本新");
        assert_eq!(
            info.release_url,
            "https://github.com/smcloudcat/felldl/releases/tag/v9.9.9"
        );
        assert_eq!(info.published_at, "2026-11-25T04:20:00Z");
        assert!(info.assets.is_empty());
    }

    #[test]
    fn version_json_parsing() {
        let body = serde_json::json!({
            "version": "v9.9.9",
            "release_url": "https://example.invalid/tag/v9.9.9",
            "published_at": "2026-11-25T00:00:00Z",
            "notes": "hello"
        });
        let info = info_from_version_json(&body).expect("应能解析");
        assert_eq!(info.latest_version, "9.9.9");
        assert!(info.has_update);
        assert_eq!(info.release_url, "https://example.invalid/tag/v9.9.9");
        assert_eq!(info.notes, "hello");

        // 只给 version 时，release_url 自动按标签拼出来
        let minimal = serde_json::json!({ "version": "9.9.9" });
        let info = info_from_version_json(&minimal).unwrap();
        assert_eq!(
            info.release_url,
            "https://github.com/smcloudcat/felldl/releases/tag/v9.9.9"
        );

        // 缺字段要报错，而不是当成 0.0.0
        let err = info_from_version_json(&serde_json::json!({})).unwrap_err();
        assert!(err.contains("version"), "{err}");
    }

    #[test]
    fn stable_atom_parser_skips_prerelease_entries() {
        let xml = r#"<feed>
  <entry><title>v2.0.0-rc.1</title><updated>2026-12-01T00:00:00Z</updated><link href="https://github.com/smcloudcat/felldl/releases/tag/v2.0.0-rc.1"/></entry>
  <entry><title>v1.9.0</title><updated>2026-11-30T00:00:00Z</updated><link href="https://github.com/smcloudcat/felldl/releases/tag/v1.9.0"/></entry>
</feed>"#;
        let info = parse_atom(xml).expect("应跳过预发布并找到稳定版本");
        assert_eq!(info.latest_version, "1.9.0");
        assert_eq!(
            info.release_url,
            "https://github.com/smcloudcat/felldl/releases/tag/v1.9.0"
        );
    }

    #[test]
    fn atom_feed_without_entry_errors() {
        let err = parse_atom("<feed></feed>").unwrap_err();
        assert!(err.contains("没有条目"), "错误应说明缺少条目: {err}");
    }

    /// 缓存读写：写进去能原样读出来，文件损坏时退回默认值
    #[test]
    fn cache_roundtrip_and_corruption() {
        let dir = std::env::temp_dir().join(format!("felldl-upd-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("update-cache.json");

        let info = super::UpdateInfo {
            current_version: "0.3.6".into(),
            latest_version: "0.3.7".into(),
            has_update: true,
            release_url: "https://example.invalid/rel".into(),
            notes: "notes".into(),
            published_at: "2026-11-25T00:00:00Z".into(),
            assets: vec![super::UpdateAsset {
                name: "a.exe".into(),
                download_url: "https://example.invalid/a.exe".into(),
                size: 42,
            }],
            note: None,
        };
        let cache = UpdateCache {
            checked_at: 12345,
            etag: Some("W/\"abc\"".into()),
            info: Some(info),
            app_version: env!("CARGO_PKG_VERSION").into(),
        };
        save_cache(&path, &cache);

        let back = load_cache(&path);
        assert_eq!(back.checked_at, 12345);
        assert_eq!(back.etag.as_deref(), Some("W/\"abc\""));
        let info = back.info.expect("应能读回 info");
        assert_eq!(info.latest_version, "0.3.7");
        assert_eq!(info.assets.len(), 1);
        assert!(info.has_update);

        // 版本升级后旧缓存必须整份作废（否则会看到「更新完还显示旧版本」）
        let mut stale = load_cache(&path);
        stale.app_version = "0.0.1".into();
        save_cache(&path, &stale);
        let after_upgrade = load_cache(&path);
        assert!(after_upgrade.info.is_none(), "版本变化后不应复用旧结果");

        std::fs::write(&path, "{not json").unwrap();
        let broken = load_cache(&path);
        assert_eq!(broken.checked_at, 0);
        assert!(broken.info.is_none(), "损坏的缓存应退回默认值");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 背景图 base64 编解码：与真实图片字节完全一致，非法输入要报错
    #[test]
    fn background_base64_roundtrip() {
        use super::{b64_decode, b64_encode, image_mime};

        // 覆盖三种 padding 情况（长度 %3 = 0/1/2）
        for data in [
            b"".to_vec(),
            b"a".to_vec(),
            b"ab".to_vec(),
            b"abc".to_vec(),
            (0u8..=255).collect::<Vec<u8>>(),
        ] {
            let enc = b64_encode(&data);
            assert_eq!(b64_decode(&enc).unwrap(), data, "编码应可无损还原");
        }
        // 标准向量，确认没有写错字母表
        assert_eq!(b64_encode(b"Man"), "TWFu");
        assert_eq!(b64_encode(b"Ma"), "TWE=");

        // 前端传的是完整 data URL，也要能兼容
        assert_eq!(
            b64_decode("data:image/png;base64,TWFu").unwrap(),
            b"Man".to_vec()
        );
        assert!(b64_decode("!!!").is_err());
        assert!(b64_decode("TWF").is_err(), "长度不是 4 的倍数应报错");

        assert_eq!(image_mime("/a/b/c.PNG"), "image/png");
        assert_eq!(image_mime("x.jpeg"), "image/jpeg");
        assert_eq!(image_mime("x.webp"), "image/webp");
        assert_eq!(image_mime("x.unknown"), "image/png");
    }

    /// 更新包文件名过滤：只留 basename，挡住路径穿越
    #[test]
    fn update_file_name_is_sanitized() {
        use super::safe_file_name;
        assert_eq!(
            safe_file_name("Felldl-0.3.8-win-x64.exe"),
            "Felldl-0.3.8-win-x64.exe"
        );
        assert_eq!(safe_file_name("../../evil/x.exe"), "x.exe");
        assert_eq!(safe_file_name("..\\..\\windows\\system32\\y.exe"), "y.exe");
        assert_eq!(safe_file_name("a b@c.exe"), "a_b_c.exe");
        // 全是点 / 空名不能当文件名用，退回固定名
        assert_eq!(safe_file_name("..."), "felldl-update.bin");
        assert_eq!(safe_file_name(""), "felldl-update.bin");
    }

    /// 实测 ETag 复用：第二次带 If-None-Match 应拿到 304（不消耗配额）
    #[tokio::test]
    async fn if_none_match_returns_304() {
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(12))
            .user_agent("felldl-updater")
            .build()
            .unwrap();
        let first = match client
            .get(crate::UPDATE_RELEASE_API)
            .header("Accept", "application/vnd.github+json")
            .send()
            .await
        {
            Ok(r) => r,
            Err(e) => {
                eprintln!("网络不可用，跳过: {e}");
                return;
            }
        };
        if first.status() != reqwest::StatusCode::OK {
            eprintln!("匿名配额不可用（{}），跳过", first.status());
            return;
        }
        let etag = match first
            .headers()
            .get("etag")
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string())
        {
            Some(e) => e,
            None => {
                eprintln!("响应没有 ETag，跳过");
                return;
            }
        };
        let second = client
            .get(crate::UPDATE_RELEASE_API)
            .header("Accept", "application/vnd.github+json")
            .header("If-None-Match", etag)
            .send()
            .await
            .expect("第二次请求失败");
        assert_eq!(
            second.status(),
            reqwest::StatusCode::NOT_MODIFIED,
            "带 If-None-Match 应返回 304"
        );
    }

    /// 实测 version.json 兜底源（仓库还没推 version.json 或网络不通时跳过）
    #[tokio::test]
    async fn version_json_live() {
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(12))
            .user_agent("felldl-updater")
            .build()
            .unwrap();
        match super::fetch_version_json(&client).await {
            Ok(info) => {
                assert!(!info.latest_version.is_empty(), "版本号不应为空");
                assert!(
                    info.release_url.starts_with("http"),
                    "发布页地址应为 http(s)"
                );
            }
            Err(e) => eprintln!("version.json 源不可用，跳过: {e}"),
        }
    }

    /// 实测 GitHub Releases 接口（限流时跳过，避免把网络状况当成代码问题）
    ///
    /// 需要真实外网与可信证书链：离线、代理拦截（自签 CA）环境下必然失败，
    /// 默认忽略，用 `cargo test -- --ignored github_endpoint_reachable` 手动跑。
    #[ignore = "需要联网：离线或代理中间人环境下会因证书链失败"]
    #[tokio::test]
    async fn github_endpoint_reachable() {
        let body = reqwest::Client::new()
            .get(crate::UPDATE_RELEASE_API)
            .header("Accept", "application/vnd.github+json")
            .header("User-Agent", "felldl-updater")
            .timeout(std::time::Duration::from_secs(12))
            .send()
            .await
            .expect("请求 GitHub 失败");
        if body.status() == reqwest::StatusCode::FORBIDDEN
            || body.status() == reqwest::StatusCode::TOO_MANY_REQUESTS
        {
            eprintln!("匿名配额已用尽，跳过接口结构校验");
            return;
        }
        assert!(body.status().is_success(), "releases 列表应可访问");
        let json: serde_json::Value = body.json().await.expect("解析 JSON 失败");
        let arr = json.as_array().expect("应返回数组");
        assert!(!arr.is_empty(), "至少存在一个 release");
        assert!(arr[0]["tag_name"].is_string(), "tag_name 缺失");
    }
}

#[tauri::command]
async fn show_in_folder(app: tauri::AppHandle, path: String) -> Result<(), String> {
    #[cfg(target_os = "android")]
    {
        return android::reveal(&app, &path);
    }
    #[cfg(not(target_os = "android"))]
    {
        reveal_path(&app, &path)
    }
}

/// 列出本机网络接口的 IP 地址（IPv4 + IPv6），用于「绑定网络接口」设置
#[tauri::command]
async fn list_interfaces() -> Result<Vec<String>, String> {
    let mut v: Vec<std::net::IpAddr> = Vec::new();
    for ip in if_addrs::get_if_addrs()
        .map_err(|e| e.to_string())?
        .into_iter()
        .map(|i| i.ip())
    {
        if !v.contains(&ip) {
            v.push(ip);
        }
    }
    Ok(v.into_iter().map(|i| i.to_string()).collect())
}

#[tauri::command]
async fn pick_folder(app: tauri::AppHandle) -> Result<Option<String>, String> {
    // 桌面对话框支持选择目录
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    {
        use tauri_plugin_dialog::DialogExt;
        let (tx, rx) = std::sync::mpsc::channel();
        app.dialog().file().pick_folder(move |p| {
            let _ = tx.send(p);
        });
        // 阻塞等待用户选择（在 async 命令里用 spawn_blocking 避免卡 runtime）
        let picked = tokio::task::spawn_blocking(move || rx.recv().ok().flatten())
            .await
            .map_err(|e| e.to_string())?;
        Ok(picked.map(|p| p.to_string()))
    }
    // 移动端 dialog 插件没有目录选择 API：返回 None，前端回落到系统默认下载目录
    #[cfg(any(target_os = "android", target_os = "ios"))]
    {
        let _ = app;
        Ok(None)
    }
}

// ───────────────────────── 自定义背景图 ─────────────────────────
// 前端用 <input type=file> 读图（桌面 / 安卓都可用系统选择器），把 base64 传过来，
// 这里落盘到应用数据目录，启动时再读回 data URL。
// 刻意不把图片塞进 settings.json：几 MB 的 base64 会让每次读写设置都变慢。

const BACKGROUND_MAX_BYTES: usize = 16 * 1024 * 1024;

const B64_TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

fn b64_encode(data: &[u8]) -> String {
    let mut out = String::with_capacity((data.len() + 2) / 3 * 4);
    for chunk in data.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(B64_TABLE[(n >> 18) as usize & 63] as char);
        out.push(B64_TABLE[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            B64_TABLE[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            B64_TABLE[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

fn b64_val(c: u8) -> Option<u8> {
    match c {
        b'A'..=b'Z' => Some(c - b'A'),
        b'a'..=b'z' => Some(c - b'a' + 26),
        b'0'..=b'9' => Some(c - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}

fn b64_decode(s: &str) -> Result<Vec<u8>, String> {
    // 兼容完整 data URL：data:image/png;base64,xxxx
    let s = s.splitn(2, "base64,").last().unwrap_or(s);
    let bytes: Vec<u8> = s.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    if bytes.len() % 4 != 0 {
        return Err("图片数据不完整".into());
    }
    let mut out = Vec::with_capacity(bytes.len() / 4 * 3);
    for chunk in bytes.chunks(4) {
        let mut n = 0u32;
        let mut pad = 0;
        for (i, &c) in chunk.iter().enumerate() {
            if c == b'=' {
                pad += 1;
                n <<= 6;
                continue;
            }
            let v = b64_val(c).ok_or_else(|| "图片数据格式错误".to_string())?;
            n = (n << 6) | v as u32;
            let _ = i;
        }
        out.push((n >> 16) as u8);
        if pad < 2 {
            out.push((n >> 8) as u8);
        }
        if pad < 1 {
            out.push(n as u8);
        }
    }
    Ok(out)
}

fn image_mime(path: &str) -> &'static str {
    let ext = std::path::Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "gif" => "image/gif",
        "bmp" => "image/bmp",
        "avif" => "image/avif",
        "svg" => "image/svg+xml",
        _ => "image/png",
    }
}

/// 保存背景图：`data` 可以是纯 base64 或 `data:image/png;base64,...`
#[tauri::command]
async fn save_background(
    app: tauri::AppHandle,
    data: String,
    ext: String,
) -> Result<String, String> {
    let payload = data.splitn(2, "base64,").last().unwrap_or(&data);
    let bytes = b64_decode(payload)?;
    if bytes.is_empty() {
        return Err("图片内容为空".into());
    }
    if bytes.len() > BACKGROUND_MAX_BYTES {
        return Err(format!(
            "图片过大（{:.1} MB），请选择小于 {} MB 的图片",
            bytes.len() as f64 / 1024.0 / 1024.0,
            BACKGROUND_MAX_BYTES / 1024 / 1024
        ));
    }
    let ext = {
        let e = ext.trim().trim_start_matches('.').to_ascii_lowercase();
        match e.as_str() {
            "jpg" | "jpeg" | "png" | "webp" | "gif" | "bmp" | "avif" | "svg" => e,
            _ => "png".to_string(),
        }
    };
    let dir = data_dir(&app);
    std::fs::create_dir_all(&dir).map_err(|e| format!("创建目录失败: {e}"))?;
    // 只保留一张背景图：先清掉旧的，避免换图后残留占空间
    if let Ok(rd) = std::fs::read_dir(&dir) {
        for entry in rd.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with("ui-background.") {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
    let path = dir.join(format!("ui-background.{ext}"));
    std::fs::write(&path, &bytes).map_err(|e| format!("写入图片失败: {e}"))?;
    Ok(path.to_string_lossy().to_string())
}

/// 读回背景图，返回可直接用于 CSS `url()` 的 data URL
#[tauri::command]
async fn read_background(path: String) -> Result<String, String> {
    let bytes = std::fs::read(&path).map_err(|e| format!("读取背景图失败: {e}"))?;
    Ok(format!(
        "data:{};base64,{}",
        image_mime(&path),
        b64_encode(&bytes)
    ))
}

/// 删除已保存的背景图文件
#[tauri::command]
async fn clear_background(app: tauri::AppHandle) -> Result<(), String> {
    let dir = data_dir(&app);
    if let Ok(rd) = std::fs::read_dir(&dir) {
        for entry in rd.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with("ui-background.") {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
    Ok(())
}

// ───────────────────────── 应用内直接更新 ─────────────────────────
// 更新包只有便携 exe / apk，没有安装器：
//   1. download_update 把新版本下载到应用数据目录，边下边发进度事件
//   2. apply_update（Windows）写一个延迟脚本：等本进程退出 → 覆盖旧 exe → 启动新 exe
//      （运行中的 exe 无法直接覆盖，所以必须借「退出后再拷贝」这一步）

#[derive(Clone, serde::Serialize)]
struct UpdateProgress {
    downloaded: u64,
    total: u64,
    percent: f64,
}

/// 离开作用域就复位下载单飞标记（成功、报错、提前 return 都覆盖）
struct UpdateBusyGuard<'a>(&'a std::sync::atomic::AtomicBool);

impl Drop for UpdateBusyGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, std::sync::atomic::Ordering::SeqCst);
    }
}

/// 只取文件名部分并过滤危险字符，防止路径穿越
fn safe_file_name(name: &str) -> String {
    let base = name.rsplit(['/', '\\']).next().unwrap_or(name).trim();
    let cleaned: String = base
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | '+') {
                c
            } else {
                '_'
            }
        })
        .collect();
    if cleaned.is_empty() || cleaned.starts_with('.') {
        "felldl-update.bin".into()
    } else {
        cleaned
    }
}

/// 拉取签名更新清单：任一条来源验签通过即可用。
async fn fetch_signed_manifest(
    client: &reqwest::Client,
) -> Result<(String, felldl_core::update::Payload), IpcError> {
    let mut last_err = String::from("更新清单源均不可用");
    // 有任何一次是「签名/格式不对」就不该让用户反复重试：换源结果一样，得等人修清单
    let mut saw_verify_error = false;
    for url in UPDATE_MANIFEST_JSON {
        let resp = match client
            .get(url)
            .timeout(std::time::Duration::from_secs(6))
            .send()
            .await
        {
            Ok(r) => r,
            Err(e) => {
                last_err = format!("{url} 请求失败: {e}");
                continue;
            }
        };
        if !resp.status().is_success() {
            last_err = format!("{url} 返回 HTTP {}", resp.status().as_u16());
            continue;
        }
        let text = match resp.text().await {
            Ok(t) => t,
            Err(e) => {
                last_err = format!("{url} 读取失败: {e}");
                continue;
            }
        };
        match felldl_core::update::parse_and_verify(&text) {
            Ok(payload) => return Ok((text, payload)),
            Err(e) => {
                saw_verify_error = true;
                last_err = format!("{url}: {e:#}");
            }
        }
    }
    let message = format!("无法获取更新签名清单：{last_err}。可到 Release 页面手动下载安装包");
    let err = IpcError::new(
        if saw_verify_error {
            "update.manifest_sig"
        } else {
            "update.manifest"
        },
        message,
    );
    Err(if saw_verify_error {
        err
    } else {
        err.retryable()
    })
}

/// 单条线路「多久没有新数据」就判定卡死并换源。
/// 国内直连 GitHub Releases 常见「TCP 连上了但一直不吐数据」，
/// reqwest 的总超时是 30 分钟，不给这个上限用户就只能干等。
const UPDATE_IDLE_SECS: u64 = 25;
/// 20 秒还不到 1 MB 视为「慢源」，换下一条线路（已有字节会续传，不白下）
const UPDATE_SLOW_WINDOW: std::time::Duration = std::time::Duration::from_secs(20);
const UPDATE_SLOW_MIN_BYTES: u64 = 1024 * 1024;

async fn open_part(path: &std::path::Path, append: bool) -> Result<tokio::fs::File, IpcError> {
    let mut opt = tokio::fs::OpenOptions::new();
    opt.write(true);
    if append {
        opt.append(true);
    } else {
        opt.create(true).truncate(true);
    }
    opt.open(path).await.map_err(|e| {
        IpcError::from_anyhow(
            "update.disk",
            &anyhow::Error::from(e).context("创建更新临时文件失败"),
        )
    })
}

/// 按候选列表把更新包下载到 `.part`。
///
/// - 直连失败 / 长时间无数据 / 速度过慢 → 自动换下一条线路；
/// - 换源时用 `Range` 从已下载的字节续传，不重头再来；
/// - 返回 `Ok` 只代表字节数收满，内容是否可信由后面的验签 + sha256 决定。
async fn download_artifact_to_part<F>(
    client: &reqwest::Client,
    candidates: &[String],
    part_path: &std::path::Path,
    total: u64,
    on_progress: &F,
) -> Result<(), IpcError>
where
    F: Fn(u64, u64) + Sync,
{
    use tokio::io::AsyncWriteExt as _;

    let mut errors: Vec<String> = Vec::new();
    // 每条线路的失败都来自 HTTP 状态码时，用状态码决定「值不值得重试」；
    // 中间只要出现过网络层失败，就统一按可重试的网络错误报
    let mut all_http = true;
    let mut last_http: Option<u16> = None;
    for (idx, url) in candidates.iter().enumerate() {
        let has_next = idx + 1 < candidates.len();
        // 上一次尝试可能已经下了一截：能续就续
        let mut have = tokio::fs::metadata(part_path)
            .await
            .map(|m| m.len())
            .unwrap_or(0);
        if have > total {
            let _ = tokio::fs::remove_file(part_path).await;
            have = 0;
        }
        if total > 0 && have == total {
            return Ok(());
        }

        let mut req = client
            .get(url)
            .header(reqwest::header::ACCEPT_ENCODING, "identity");
        if have > 0 {
            req = req.header(reqwest::header::RANGE, format!("bytes={have}-"));
        }
        let mut resp = match req.send().await {
            Ok(r) => r,
            Err(e) => {
                all_http = false;
                errors.push(format!("{url}: {e}"));
                continue;
            }
        };
        if !resp.status().is_success() {
            let code = resp.status().as_u16();
            last_http = Some(code);
            errors.push(format!("{url}: HTTP {code}"));
            continue;
        }
        all_http = false;
        // 206 才是按 Range 续传；200 说明服务端忽略了 Range，只能从头写
        let resumed = resp.status() == reqwest::StatusCode::PARTIAL_CONTENT && have > 0;
        let mut downloaded: u64 = if resumed { have } else { 0 };
        let mut file = open_part(part_path, resumed).await?;

        let started = std::time::Instant::now();
        let attempt_start_bytes = downloaded;
        let mut last_emit = std::time::Instant::now();
        let mut switch_reason: Option<String> = None;

        loop {
            let chunk = match tokio::time::timeout(
                std::time::Duration::from_secs(UPDATE_IDLE_SECS),
                resp.chunk(),
            )
            .await
            {
                Err(_) => {
                    all_http = false;
                    switch_reason = Some(format!("{url}: {UPDATE_IDLE_SECS} 秒没有新数据"));
                    break;
                }
                Ok(Ok(Some(c))) => c,
                Ok(Ok(None)) => break,
                Ok(Err(e)) => {
                    switch_reason = Some(format!("{url}: 下载中断 {e}"));
                    break;
                }
            };
            // 清单已经声明了长度：超长直接中止，避免被灌满磁盘
            if downloaded + chunk.len() as u64 > total {
                let _ = tokio::fs::remove_file(part_path).await;
                return Err(IpcError::new(
                    "update.oversize",
                    "更新包超过清单声明的长度，已中止",
                ));
            }
            file.write_all(&chunk).await.map_err(|e| {
                IpcError::from_anyhow(
                    "update.disk",
                    &anyhow::Error::from(e).context("写入更新包失败"),
                )
            })?;
            downloaded += chunk.len() as u64;
            if last_emit.elapsed().as_millis() >= 200 || downloaded >= total {
                last_emit = std::time::Instant::now();
                on_progress(downloaded, total);
            }
            if downloaded >= total {
                break;
            }
            if has_next
                && started.elapsed() >= UPDATE_SLOW_WINDOW
                && downloaded.saturating_sub(attempt_start_bytes) < UPDATE_SLOW_MIN_BYTES
            {
                switch_reason = Some(format!(
                    "{url}: 速度过慢（{} KB / {} 秒）",
                    downloaded.saturating_sub(attempt_start_bytes) / 1024,
                    started.elapsed().as_secs()
                ));
                break;
            }
        }
        // 落盘后再考虑换源：已写的字节要保住，下一条线路从断点续
        file.flush().await.map_err(|e| {
            IpcError::from_anyhow(
                "update.disk",
                &anyhow::Error::from(e).context("刷新更新包失败"),
            )
        })?;
        drop(file);

        if downloaded >= total {
            on_progress(total, total);
            return Ok(());
        }
        if let Some(reason) = switch_reason {
            errors.push(reason);
            continue;
        }
        errors.push(format!("{url}: 只收到 {downloaded}/{total} 字节"));
    }

    let message = format!(
        "连接更新源失败（已尝试 {} 条线路）：{}。可到 Release 页面手动下载安装包",
        candidates.len(),
        errors.join("；")
    );
    if all_http {
        if let Some(code) = last_http {
            let mut err = IpcError::http_status("update.http", code);
            err.message = message;
            return Err(err);
        }
    }
    Err(IpcError::new("update.network", message).retryable())
}

/// 下载更新包。**URL 与文件名都来自签名清单**，不接受前端传参：
/// 前端只能决定「要不要更新」，不能决定「从哪里下载什么」。
#[tauri::command]
async fn download_update(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
    verified: State<'_, VerifiedUpdates>,
) -> Result<String, IpcError> {
    // 单飞：同一时刻只允许一个更新下载。并发写同一个 .part 会互相截断，
    // 最后即便验签通过不了，也已经白费了流量。
    if state
        .update_busy
        .swap(true, std::sync::atomic::Ordering::SeqCst)
    {
        return Err(IpcError::new("update.busy", "已有更新正在下载，请稍候").retryable());
    }
    let _busy = UpdateBusyGuard(&state.update_busy);

    let current = env!("CARGO_PKG_VERSION");
    let (platform, arch) = (current_platform(), current_arch());

    // 更新包体积大、又常走 GitHub，DNS 污染时最先受影响：
    // 设置里配了自定义 DNS（含 DoH）就让更新下载也走它
    let settings = state.engine.settings();
    let mut cb = reqwest::Client::builder()
        .user_agent(concat!("Felldl/", env!("CARGO_PKG_VERSION")))
        // 连接阶段最多等 10 秒：国内直连 GitHub 常常是「握手就挂」，
        // 等 15 秒再换源太久了，后面还有镜像可以试
        .connect_timeout(std::time::Duration::from_secs(10))
        .timeout(std::time::Duration::from_secs(1800));
    cb = felldl_core::dns::attach(cb, &settings);
    let client = cb
        .build()
        .map_err(|e| IpcError::new("update.client", format!("创建下载客户端失败: {e}")))?;

    // ① 先拿签名清单，确认「这个版本 / 这个平台」确实存在且比当前新
    // 已经是结构化错误（带 code/retryable），别再降级成字符串
    let (manifest_text, payload) = fetch_signed_manifest(&client).await?;
    if !felldl_core::update::version_gt(&payload.version, current) {
        return Err(IpcError::new(
            "update.no_newer",
            format!(
                "清单版本 {} 不高于当前版本 {current}，无需更新",
                payload.version
            ),
        ));
    }
    let artifact = felldl_core::update::pick_artifact(&payload, platform, arch)
        .map_err(|e| IpcError::new("update.unsupported", format!("{e:#}")))?;
    if !artifact.url.to_ascii_lowercase().starts_with("https://") {
        return Err(IpcError::new(
            "update.insecure",
            "更新清单里的产物地址不是 https，已拒绝下载",
        ));
    }

    // ② 先写 .part，校验通过后才改名到最终位置
    let dir = update_dir(&app);
    tokio::fs::create_dir_all(&dir).await.map_err(|e| {
        IpcError::from_anyhow(
            "update.disk",
            &anyhow::Error::from(e).context("创建更新目录失败"),
        )
    })?;
    let file_name = safe_file_name(
        artifact
            .url
            .rsplit('/')
            .next()
            .filter(|s| !s.is_empty())
            .unwrap_or("felldl-update.bin"),
    );
    let final_path = dir.join(&file_name);
    let part_path = dir.join(format!("{file_name}.part"));
    let _ = tokio::fs::remove_file(&part_path).await;

    let total = artifact.size;
    // 更新包内容由签名清单的 sha256 钉死，走公共镜像不存在被投毒的问题，
    // 所以默认「直连 → 失败/过慢自动换镜像」，不用等用户先开下载镜像。
    let candidates = felldl_core::update::download_candidates_for(
        &artifact.url,
        &settings.update_source,
        &settings.update_mirror_custom,
    );
    let progress_app = app.clone();
    download_artifact_to_part(
        &client,
        &candidates,
        &part_path,
        total,
        &|downloaded, total| {
            let _ = progress_app.emit(
                "update://progress",
                UpdateProgress {
                    downloaded,
                    total,
                    percent: (downloaded as f64 / total.max(1) as f64 * 100.0).min(100.0),
                },
            );
        },
    )
    .await?;

    // ③ 验签 + 长度 + 摘要 + 平台/版本，全部通过才有 VerifiedUpdate
    let verified_update = match felldl_core::update::verify_for_install(
        &manifest_text,
        platform,
        arch,
        current,
        &part_path,
    ) {
        Ok(v) => v,
        Err(e) => {
            let _ = tokio::fs::remove_file(&part_path).await;
            // 签名 / 摘要 / 长度 / 平台任一不符：重试同一个源不会有别的结果
            return Err(IpcError::new(
                "update.verify",
                format!("更新包校验失败：{e:#}"),
            ));
        }
    };

    let _ = app.emit(
        "update://progress",
        UpdateProgress {
            downloaded: total,
            total,
            percent: 100.0,
        },
    );

    // ④ 校验通过后才改名到最终路径，并登记到一次性 token
    let verified_update = match verified_update.move_to(&final_path) {
        Ok(v) => v,
        Err(e) => {
            let _ = tokio::fs::remove_file(&part_path).await;
            return Err(IpcError::new(
                "update.disk",
                format!("更新包落地失败：{e:#}"),
            ));
        }
    };
    Ok(verified.insert(verified_update))
}

/// 应用更新：只接受 download_update 返回的 token（不接受路径）。
/// Windows 用自己的隐藏 helper 进程做替换并重启，其它平台交给系统安装。
#[tauri::command]
async fn apply_update(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
    verified: State<'_, VerifiedUpdates>,
    token: String,
) -> Result<String, IpcError> {
    // 安卓：没有「安装未知应用」授权时，连 token 都不该消费——
    // 用户去设置里授权回来后还能直接重试，不必把几十 MB 的更新包再下一遍。
    #[cfg(target_os = "android")]
    {
        // 只有「明确没授权」才拦。查不出来（None）就继续装：系统安装器自己会兜底，
        // 把用户卡在「查询失败」上什么也做不了。
        if android::install_permission(&app) == Some(false) {
            // 授完权可以原地重试：token 还没消费，不必把几十 MB 再下一遍
            return Err(IpcError::new(
                "install.need_permission",
                "需要允许「安装未知应用」才能更新",
            )
            .retryable());
        }
    }

    let update = verified
        .take(&token)
        .ok_or_else(|| IpcError::new("update.token", "更新包未通过校验或已失效，请重新下载"))?;

    // 先把进行中的任务暂停落盘（pause 会保存 checkpoint），
    // 否则更新重启后可能带着过期进度回来，把"填零"当成已下载。
    let running: Vec<String> = state
        .engine
        .snapshot()
        .into_iter()
        .filter(|t| {
            matches!(
                t.state,
                felldl_core::TaskState::Downloading | felldl_core::TaskState::Queued
            )
        })
        .map(|t| t.id)
        .collect();
    for id in running {
        let _ = state.engine.pause(&id).await;
    }

    #[cfg(target_os = "windows")]
    {
        let exe = std::env::current_exe()
            .map_err(|e| IpcError::new("update.helper", format!("定位当前程序失败: {e}")))?;
        // 不再写 .cmd 脚本：直接以独立进程拉起「自己」的隐藏 helper，
        // 参数走 argv（文件名里的空格/&/%/括号不会被二次解析）。
        // helper 会等本进程真正退出后再替换，并负责失败回滚。
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let mut cmd = std::process::Command::new(&exe);
        cmd.arg(crate::update_helper::HELPER_FLAG)
            .arg("--from")
            .arg(update.path())
            .arg("--to")
            .arg(&exe)
            .arg("--restart")
            .creation_flags(CREATE_NO_WINDOW);
        match cmd.spawn() {
            Ok(child) => log::info!("[update] 已启动更新 helper pid={}", child.id()),
            Err(e) => {
                return Err(IpcError::new(
                    "update.helper",
                    format!("启动更新程序失败: {e}"),
                ))
            }
        }
        // 给 helper 一点时间起跑再退出，避免极端情况下父子同时被回收
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        app.exit(0);
        Ok("restarting".into())
    }
    // 安卓：先核对「这确实是本应用的新版本、签名一致」，再用 content:// 拉起安装器。
    #[cfg(target_os = "android")]
    {
        let path = update.path().to_string_lossy().to_string();
        let version_code = update.version_code;
        match install_android_update(&app, &path, version_code) {
            Ok(v) => Ok(v),
            Err(e) => {
                // 仅仅是没给「安装未知应用」授权：包还是验过签的那个，
                // 放回 token，用户从设置页回来后点「重试」就能直接装。
                if e.code == "install.need_permission" {
                    verified.restore(&token, update);
                }
                Err(e)
            }
        }
    }
    // 其它桌面平台：能原地换（AppImage / 裸二进制）就换掉再重启，
    // 换不掉（dmg / deb）交回系统安装器。两种都要如实告诉前端结果。
    #[cfg(all(not(target_os = "windows"), not(target_os = "android")))]
    {
        use tauri_plugin_opener::OpenerExt;
        if let Some(target) = unix_update::replace_target(update.path()) {
            if let Ok(exe) = std::env::current_exe() {
                let mut cmd = std::process::Command::new(&exe);
                cmd.arg(crate::update_helper::HELPER_FLAG)
                    .arg("--from")
                    .arg(update.path())
                    .arg("--to")
                    .arg(&target)
                    // 等本进程退出：Unix 上 rename 不等也行，但新实例会撞单实例锁
                    .arg("--wait-pid")
                    .arg(std::process::id().to_string())
                    .arg("--restart");
                if cmd.spawn().is_ok() {
                    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                    app.exit(0);
                    return Ok("restarting".into());
                }
            }
        }
        // open_path 要 String：Path 在非 UTF-8 路径上只能 lossy（此时系统安装器
        // 多半也打不开，下面的 Err 分支会如实返回 "manual"）
        match app
            .opener()
            .open_path(update.path().to_string_lossy().to_string(), None::<&str>)
        {
            Ok(_) => Ok("opened".into()),
            Err(_) => Ok("manual".into()),
        }
    }
}

/// 安卓安装的公共路径：包名/签名/版本校验 → `content://` 拉起系统安装器。
///
/// 不能走 `tauri-plugin-opener`：它把路径当 URL 交给 ACTION_VIEW，Android 上
/// 要么找不到启动器（静默失败），要么因 `file://` 直接 `FileUriExposedException`。
///
/// `declared_version_code` 是「我们验过的那个版本」：真实更新来自签名清单，
/// debug 测试入口传 APK 自身的 versionCode（见 `debug_install_staged_update`）。
#[cfg(target_os = "android")]
fn install_android_update(
    app: &tauri::AppHandle,
    path: &str,
    declared_version_code: Option<u64>,
) -> Result<String, IpcError> {
    let pkg = app.config().identifier.clone();
    let installed = android::installed_apk_info(app, &pkg).map_err(|e| {
        IpcError::new(
            "install.unavailable",
            format!("读取已安装版本信息失败：{e}"),
        )
    })?;
    let apk = android::apk_info(app, path)
        .map_err(|e| IpcError::new("install.unavailable", format!("更新包不可用：{e}")))?;
    apk_update::verify_installable(&pkg, &installed, &apk, declared_version_code)
        .map_err(|e| IpcError::new("install.rejected", format!("{e}")))?;
    // Kotlin 侧已经带 `install.no_handler` / `install.uri_denied` 这类码，原样透传
    android::install_apk(app, path).map_err(|e| IpcError::from_coded(e, "install.failed"))?;
    Ok("installing".into())
}

/// **仅 debug 构建**：把 `debug-updates/` 下最新的 APK 当作「已校验的更新包」，
/// 走与真实更新**完全相同**的安装分支（权限 → 校验 → content:// 拉起安装器）。
///
/// 为什么需要它：真实更新只认签名清单里的 https 包，而清单在 GitHub 上。
/// 发布前不可能用正式源在真机上验证「授权引导 → 安装器 → 版本变化」，
/// 这个入口让同一段代码可以在真机上被驱动；release 构建里不会注册这个命令。
///
/// 用法（debug APK 已安装）：
/// ```text
/// adb push update.apk /data/local/tmp/u.apk
/// adb shell "run-as com.felldl.app mkdir -p cache/debug-updates"
/// adb shell "cat /data/local/tmp/u.apk | run-as com.felldl.app sh -c 'cat > cache/debug-updates/u.apk'"
/// ```
/// 然后在设置页点「安装暂存的 APK（debug）」（`debug_capabilities` 为 true 时按钮才出现）。
///
/// 注意用独立的 `debug-updates/` 目录：`updates/` 会被启动时的清理逻辑删掉，
/// 那是真实更新的缓存，不能当测试暂存区。
#[cfg(all(target_os = "android", debug_assertions))]
#[tauri::command]
async fn debug_install_staged_update(app: tauri::AppHandle) -> Result<String, IpcError> {
    if android::install_permission(&app) == Some(false) {
        return Err(IpcError::new(
            "install.need_permission",
            "需要允许「安装未知应用」才能更新",
        )
        .retryable());
    }
    let dir = update_dir(&app)
        .parent()
        .map(|p| p.join("debug-updates"))
        .unwrap_or_else(|| data_dir(&app).join("debug-updates"));
    let mut newest: Option<(std::time::SystemTime, std::path::PathBuf)> = None;
    let entries = std::fs::read_dir(&dir).map_err(|e| {
        IpcError::new(
            "install.unavailable",
            format!("读取 {} 失败：{e}", dir.display()),
        )
    })?;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("apk") {
            continue;
        }
        let mtime = entry
            .metadata()
            .and_then(|m| m.modified())
            .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
        if newest.as_ref().map(|(t, _)| mtime > *t).unwrap_or(true) {
            newest = Some((mtime, path));
        }
    }
    let (_, path) = newest.ok_or_else(|| {
        IpcError::new(
            "install.unavailable",
            format!("{} 里没有 apk（先用 adb 推一个进去）", dir.display()),
        )
    })?;
    let path = path.to_string_lossy().to_string();
    // 声明版本 = APK 自身：等价于「清单声明的就是这个包」，其余校验照常执行
    let apk = android::apk_info(&app, &path)
        .map_err(|e| IpcError::new("install.unavailable", format!("暂存包不可用：{e}")))?;
    install_android_update(&app, &path, Some(apk.version_code))
}

/// 非安卓 / release 构建里的同名占位：命令表保持一份，但永远不会执行安装。
/// （release 包里既没有暂存目录的读取逻辑，也没有拉安装器的分支。）
#[cfg(not(all(target_os = "android", debug_assertions)))]
#[tauri::command]
async fn debug_install_staged_update(_app: tauri::AppHandle) -> Result<String, IpcError> {
    Err(IpcError::new(
        "install.unsupported",
        "仅 debug 安卓构建可用于暂存包安装",
    ))
}

/// 告诉前端「当前构建有哪些调试用能力」。
///
/// 前端据此决定是否显示「安装暂存的 APK」按钮：release 包里恒为 false，
/// 不需要用户去开发者工具里改 localStorage 才能测。
#[tauri::command]
fn debug_capabilities() -> serde_json::Value {
    let staged_install = cfg!(all(target_os = "android", debug_assertions));
    serde_json::json!({ "staged_install": staged_install })
}

/// 下载中的临时文件路径（与 `felldl_core::util::part_path` 保持一致）
#[cfg_attr(target_os = "android", allow(dead_code))] // 安卓没有「打开/定位文件」的桌面分支
fn in_progress_part(p: &std::path::Path) -> std::path::PathBuf {
    let name = p
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    p.with_file_name(format!("{name}.part"))
}

/// 打开/定位前的统一校验：路径必须存在、类型受支持，且不能是「还在下载」。
///
/// 抽成纯函数是为了能单测——真正的 `open_path` 需要 `AppHandle`（会真的拉起文件管理器），
/// 而「哪些路径该被拦住」的判断不该只能靠人点。
#[cfg(not(target_os = "android"))]
fn check_path_ready(path: &str, verb: &str) -> Result<(), String> {
    let p = std::path::Path::new(path);
    // 未完成的下载只有 `<名>.part` 有数据，最终路径是 0 字节占位：
    // 直接打开会得到空文件，必须明确告诉用户「还没下完」
    if in_progress_part(p).exists() {
        return Err(format!("文件仍在下载或校验中，完成后才能{verb}"));
    }
    match std::fs::metadata(p) {
        Ok(m) if m.is_file() || m.is_dir() => Ok(()),
        Ok(_) => Err(format!("不支持{verb}该类型的路径")),
        Err(e) => Err(format!("路径不可用：{e}")),
    }
}

#[cfg(not(target_os = "android"))]
fn open_path(app: &tauri::AppHandle, path: &str) -> Result<(), String> {
    use tauri_plugin_opener::OpenerExt;

    // 只用原生打开接口（Windows 下为 ShellExecuteExW），**不把用户路径拼进
    // cmd /C start 之类的命令行**：文件名里的 & % 括号都是合法字符，一旦进入
    // 二次解析就成了命令注入面。这里仍然限制允许打开的目标类型。
    check_path_ready(path, "打开")?;
    app.opener()
        .open_path(path, None::<&str>)
        .map_err(|e| e.to_string())
}

#[cfg(not(target_os = "android"))]
fn reveal_path(app: &tauri::AppHandle, path: &str) -> Result<(), String> {
    use tauri_plugin_opener::OpenerExt;

    // 定位到文件所在目录并选中它：同样走插件原生实现，
    // 不再用 `explorer /select,{path}` 这种字符串拼接方式。
    check_path_ready(path, "定位")?;
    let p = std::path::Path::new(path);
    match std::fs::metadata(p) {
        Ok(m) if m.is_file() => app
            .opener()
            .reveal_item_in_dir(p)
            .map_err(|e| e.to_string()),
        // 目录本身：直接在文件管理器中打开
        Ok(m) if m.is_dir() => app
            .opener()
            .open_path(path, None::<&str>)
            .map_err(|e| e.to_string()),
        Ok(_) => Err("不支持定位该类型的路径".into()),
        Err(e) => Err(format!("路径不可用：{e}")),
    }
}

// ───────────────────────── 网页抓取 / 嗅探 / HLS ─────────────────────────

#[tauri::command]
async fn analyze_url(
    state: State<'_, AppState>,
    url: String,
    referer: Option<String>,
) -> Result<felldl_core::grab::PageAnalysis, String> {
    let s = state.engine.settings();
    let mut b = reqwest::Client::builder()
        .user_agent(&s.user_agent)
        .connect_timeout(std::time::Duration::from_secs(20))
        .timeout(std::time::Duration::from_secs(60))
        .redirect(reqwest::redirect::Policy::limited(10));
    if let Some(pu) = s.proxy.to_url() {
        let p = reqwest::Proxy::all(&pu).map_err(|e| e.to_string())?;
        b = b.proxy(p);
    }
    // 网页嗅探同样受 DNS 污染影响，跟随设置里的自定义 DNS（含 DoH）
    b = felldl_core::dns::attach(b, &s);
    let client = b.build().map_err(|e| e.to_string())?;
    felldl_core::grab::analyze_page(
        &client,
        &felldl_core::grab::AnalyzeRequest {
            url,
            referer: referer.filter(|r| !r.trim().is_empty()),
            cookie: None,
        },
    )
    .await
    .map_err(|e| format!("{e:#}"))
}

#[tauri::command]
async fn grab_site(
    state: State<'_, AppState>,
    url: String,
    save_dir: String,
    max_depth: u32,
    max_pages: u32,
    include_assets: bool,
) -> Result<String, String> {
    state
        .engine
        .grab_site(felldl_core::grab::GrabSiteRequest {
            url,
            save_dir,
            max_depth: max_depth.clamp(1, 5),
            max_pages: max_pages.clamp(1, 500),
            include_assets,
            referer: None,
        })
        .map_err(|e| format!("{e:#}"))
}

#[tauri::command]
async fn cancel_grab(state: State<'_, AppState>, job_id: String) -> Result<bool, String> {
    Ok(state.engine.cancel_grab(&job_id))
}

/// 当前还在跑的整站抓取任务。
///
/// 抓取在引擎侧后台执行，UI 可能中途离开再回来：事件只推增量、不补发，
/// 所以重新进入抓取页时必须能主动查一次「现在有什么在跑」。
#[tauri::command]
async fn grab_jobs(state: State<'_, AppState>) -> Result<Vec<felldl_core::GrabStatus>, String> {
    Ok(state.engine.grab_status())
}

#[tauri::command]
async fn download_hls(
    state: State<'_, AppState>,
    url: String,
    save_dir: Option<String>,
    file_name: Option<String>,
) -> Result<String, String> {
    state
        .engine
        .download_hls(&url, save_dir, file_name)
        .await
        .map(|id| id)
        .map_err(|e| format!("{e:#}"))
}

// ───────────────────────── 启动 ─────────────────────────

/// 应用入口。
///
/// 桌面端由 `main.rs` 调用；移动端通过 `mobile_entry_point` 宏生成 JNI 入口，
/// 由 Android 的 MainActivity 直接调用（**这一行属性不能删**，否则 APK 启动崩溃）。
#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    #[allow(unused_mut)]
    let mut builder = tauri::Builder::default();

    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    {
        builder = builder.plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            if let Some(w) = app.get_webview_window("main") {
                let _ = w.show();
                let _ = w.unminimize();
                let _ = w.set_focus();
            }
        }));
    }

    builder
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_notification::init())
        .setup(|app| {
            let handle = app.handle().clone();
            let dir = data_dir(&handle);
            std::fs::create_dir_all(&dir).ok();

            // 日志与崩溃钩子要尽早装上：启动阶段（引擎初始化、端口绑定）崩了
            // 也得留下报告。此时还没读到用户设置，先按保守配置起，稍后覆盖。
            let log_dir = dir.join("logs");
            let _ = felldl_core::logging::init(&log_dir, false, "warn", 7);
            felldl_core::logging::install_panic_hook(&format!(
                "Felldl {} / {} / {}",
                env!("CARGO_PKG_VERSION"),
                std::env::consts::OS,
                std::env::consts::ARCH
            ));

            // 更新包只在「安装那一刻」有用：安卓装完会在新进程里回来，
            // Windows 的 helper 也已经把 exe 换走了。每次启动清一次，避免几十 MB 常驻。
            cleanup_update_cache(&handle);

            // 引擎 + 后台循环
            let engine = tauri::async_runtime::block_on(async {
                Engine::new(&dir).expect("引擎初始化失败")
            });
            let settings = engine.settings();
            // 用户设置里的开发模式 / 日志级别在这里生效
            let _ = felldl_core::logging::init(
                &log_dir,
                settings.dev_mode,
                &settings.log_level,
                settings.log_keep_days,
            );
            felldl_core::logging::set_secret(&settings.api_token);
            log::info!(
                "[app] Felldl {} 启动（{} / {}），数据目录 {}",
                env!("CARGO_PKG_VERSION"),
                std::env::consts::OS,
                std::env::consts::ARCH,
                dir.display()
            );
            let port = settings.api_port;

            // 启动本地 HTTP API（浏览器集成）
            let engine_for_api = engine.clone();
            let enabled = settings.api_enabled;
            let bound_port = tauri::async_runtime::block_on(async move {
                if enabled {
                    api::serve(engine_for_api, port).await.unwrap_or(port)
                } else {
                    port
                }
            });

            app.manage(AppState {
                engine: engine.clone(),
                api_port: parking_lot_stub::PortCell::new(bound_port),
                update_busy: std::sync::atomic::AtomicBool::new(false),
                tray_ok: std::sync::atomic::AtomicBool::new(false),
            });
            // 待安装的已校验更新包（token → VerifiedUpdate）
            app.manage(VerifiedUpdates::default());

            // 事件转发：引擎 → 前端
            let app_handle = handle.clone();
            #[cfg(target_os = "android")]
            let fgs_event_engine = engine.clone();
            let mut rx = engine.subscribe();
            tauri::async_runtime::spawn(async move {
                loop {
                    match rx.recv().await {
                        Ok(ev) => {
                            // 推给 webview 的是脱敏副本；通知/系统动作用原始事件
                            let wire = redact_event(&ev);
                            let _ = app_handle.emit("engine://event", &wire);
                            // 完成时发系统通知
                            if let EngineEvent::TaskUpdated(ref t) = ev {
                                if t.state == felldl_core::TaskState::Completed {
                                    notify_done(&app_handle, t);
                                }
                                // 安卓：一出现「开始传输」就立刻起前台服务。
                                // 不能等 2s 轮询——Android 12+ 只允许应用还在前台时启动 FGS，
                                // 等到熄屏/退到后台再启动会被系统拒绝（allowStartForeground=DENIED）。
                                #[cfg(target_os = "android")]
                                if t.state.is_active() {
                                    foreground::sync(
                                        &app_handle,
                                        fgs_event_engine.transferring_count(),
                                    );
                                }
                            }
                            // 下载后动作：关机 / 睡眠（仅桌面执行）
                            if let EngineEvent::SystemAction(action) = &ev {
                                execute_system_action(action);
                            }
                        }
                        // 广播缓冲溢出：事件已经丢了，而且不会补发。
                        // 典型后果是「最后一次事件是『已完成』」的任务永远停在旧状态。
                        // 这里显式通知前端重新拉一次权威快照（见 ui 的 subscribeResync）。
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => {
                            log::warn!("[event] 事件积压，丢弃 {n} 条，通知前端重同步");
                            let _ = app_handle.emit("engine://resync", n);
                        }
                        Err(_) => break,
                    }
                }
            });

            // 安卓：把「活跃任务数」持续翻译成前台服务的启停。
            // 2s 一轮足够（传输是否在跑不会更短地变化），也避免频繁跨 JNI。
            #[cfg(target_os = "android")]
            {
                let fgs_app = handle.clone();
                let fgs_engine = engine.clone();
                // 通知栏按钮：投递目录每秒扫一次，执行「暂停」这类命令
                native_cmd::spawn(handle.clone(), engine.clone());
                tauri::async_runtime::spawn(async move {
                    loop {
                        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
                        // 网络状态：断网期间引擎不烧自动重试次数，恢复的那一刻立刻重试
                        // （查询失败就保持上一次的判断，不能因为一次异常把重试永久挂起）
                        let net = android::network_online(&fgs_app);
                        let active = fgs_engine.transferring_count();
                        if let Ok(up) = net {
                            // 只在翻转时打一行：真机排查「为什么不续传」时这行最关键
                            if up != fgs_engine.network_available() {
                                log::info!(
                                    "[net] 网络{}（在等重试 {} 个）",
                                    if up { "恢复" } else { "断开" },
                                    fgs_engine.retry_waiting()
                                );
                            }
                            fgs_engine.set_network_available(up);
                        }
                        foreground::sync(&fgs_app, active);
                    }
                });
            }

            // 托盘不是必需能力：Linux 缺 libayatana-appindicator 时创建会失败。
            // 失败就让应用还能用（关闭窗口=退出），而不是在 setup 里 `?` 掉整个启动。
            #[cfg(not(any(target_os = "android", target_os = "ios")))]
            match setup_tray(&handle) {
                Ok(()) => {
                    if let Some(st) = app.try_state::<AppState>() {
                        st.tray_ok.store(true, std::sync::atomic::Ordering::Relaxed);
                    }
                }
                Err(e) => log::warn!("[tray] 托盘不可用（{e}）：关闭窗口将直接退出"),
            }
            Ok(())
        })
        .on_window_event(|window, event| {
            // 关闭窗口时收进托盘而不是退出（桌面端）
            #[cfg(not(any(target_os = "android", target_os = "ios")))]
            if let WindowEvent::CloseRequested { api, .. } = event {
                // 没有托盘就没有「再打开」的入口，隐藏等于把应用藏起来，
                // 这时必须按默认行为退出。
                let has_tray = window
                    .app_handle()
                    .try_state::<AppState>()
                    .map(|s| s.tray_ok.load(std::sync::atomic::Ordering::Relaxed))
                    .unwrap_or(false);
                if has_tray {
                    let _ = window.hide();
                    api.prevent_close();
                }
            }
            let _ = window;
            let _ = event;
        })
        .invoke_handler(tauri::generate_handler![
            list_tasks,
            task_stats,
            get_settings,
            add_task,
            add_tasks,
            pause_task,
            resume_task,
            batch_tasks,
            remove_task,
            clear_completed,
            pause_all,
            resume_all,
            set_task_speed_limit,
            update_settings,
            test_dns,
            get_api_info,
            app_version,
            dev_status,
            dev_tail,
            dev_read_log,
            dev_clear_logs,
            dev_open_log_dir,
            dev_export_bundle,
            dev_log,
            all_files_access,
            request_all_files_access,
            can_install_packages,
            open_install_permission_settings,
            dir_writable,
            open_file,
            show_in_folder,
            pick_folder,
            save_background,
            read_background,
            clear_background,
            check_update,
            download_update,
            apply_update,
            debug_install_staged_update,
            debug_capabilities,
            open_url,
            analyze_url,
            grab_site,
            cancel_grab,
            grab_jobs,
            download_hls,
            list_interfaces,
        ])
        .run(tauri::generate_context!())
        .expect("Felldl 启动失败");
}

/// 执行下载后动作：关机 / 睡眠。
///
/// 三个桌面平台各有各的写法，且都不需要管理员权限（macOS 用 AppleScript
/// 让 System Events 代劳，Linux 用 systemctl 的 logind 接口，都是用户会话内可用的）。
fn execute_system_action(action: &str) {
    #[cfg(target_os = "windows")]
    {
        let _ = std::process::Command::new(match action {
            "shutdown" => "shutdown",
            "sleep" => "rundll32.exe",
            _ => return,
        })
        .args(match action {
            "shutdown" => vec!["/s", "/t", "60"],
            "sleep" => vec!["powrprof.dll,SetSuspendState", "0,1,0"],
            _ => vec![],
        })
        .spawn();
    }
    #[cfg(target_os = "macos")]
    {
        let script = match action {
            // 60 秒延迟，给用户 Ctrl-C 的机会（osascript 已退出，只能用系统自身延迟）
            "shutdown" => "tell app \"System Events\" to shut down",
            "sleep" => "tell app \"System Events\" to sleep",
            _ => return,
        };
        let _ = std::process::Command::new("osascript")
            .arg("-e")
            .arg(script)
            .spawn();
    }
    #[cfg(all(
        unix,
        not(any(target_os = "macos", target_os = "android", target_os = "ios"))
    ))]
    {
        let _ = std::process::Command::new("systemctl")
            .arg(match action {
                "shutdown" => "poweroff",
                "sleep" => "suspend",
                _ => return,
            })
            .spawn();
    }
    #[cfg(target_os = "android")]
    {
        let _ = action;
    }
}

fn notify_done(app: &tauri::AppHandle, task: &Task) {
    use tauri_plugin_notification::NotificationExt;
    let enabled = app
        .try_state::<AppState>()
        .map(|s| s.engine.settings().notify_on_complete)
        .unwrap_or(true);
    if !enabled {
        return;
    }
    let _ = app
        .notification()
        .builder()
        .title("下载完成")
        .body(&task.file_name)
        .show();
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
fn setup_tray(app: &tauri::AppHandle) -> tauri::Result<()> {
    let show = MenuItem::with_id(app, "show", "显示主窗口", true, None::<&str>)?;
    let pause_all = MenuItem::with_id(app, "pause_all", "全部暂停", true, None::<&str>)?;
    let quit = MenuItem::with_id(app, "quit", "退出", true, None::<&str>)?;
    let sep = PredefinedMenuItem::separator(app)?;
    let menu = Menu::with_items(app, &[&show, &pause_all, &sep, &quit])?;

    let mut builder = TrayIconBuilder::new()
        .tooltip("Felldl · 极速下载")
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(|app, event| match event.id.as_ref() {
            "show" => {
                if let Some(w) = app.get_webview_window("main") {
                    let _ = w.show();
                    let _ = w.set_focus();
                }
            }
            "pause_all" => {
                if let Some(state) = app.try_state::<AppState>() {
                    let engine = state.engine.clone();
                    tauri::async_runtime::spawn(async move {
                        for t in engine.snapshot() {
                            if t.state.is_active() {
                                let _ = engine.pause(&t.id).await;
                            }
                        }
                    });
                }
            }
            "quit" => app.exit(0),
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                let app = tray.app_handle();
                if let Some(w) = app.get_webview_window("main") {
                    if w.is_visible().unwrap_or(false) {
                        let _ = w.hide();
                    } else {
                        let _ = w.show();
                        let _ = w.set_focus();
                    }
                }
            }
        });

    if let Some(icon) = app.default_window_icon().cloned() {
        builder = builder.icon(icon);
    }
    builder.build(app)?;
    Ok(())
}

#[cfg(test)]
mod verified_update_tests {
    use super::{current_arch, current_platform, VerifiedUpdates};
    use felldl_core::update::{file_sha256, verify_downloaded, Artifact, VerifiedUpdate};

    /// 造一个真正通过摘要校验的 VerifiedUpdate（它没有公开构造函数）
    fn verified_sample() -> (VerifiedUpdate, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("felldl-token-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("pkg.bin");
        std::fs::write(&file, b"installer-bytes").unwrap();
        let artifact = Artifact {
            platform: current_platform().to_string(),
            arch: current_arch().to_string(),
            version: "9.9.9".into(),
            url: "https://example.com/pkg.bin".into(),
            size: 15,
            sha256: file_sha256(&file).unwrap(),
            version_code: None,
        };
        let v = verify_downloaded(&artifact, &file).expect("摘要匹配应通过");
        (v, dir)
    }

    #[test]
    fn token_is_single_use_and_unknown_token_is_rejected() {
        let reg = VerifiedUpdates::default();
        let (v, dir) = verified_sample();
        let token = reg.insert(v);

        assert!(reg.take("not-a-token").is_none(), "未知 token 必须拒绝安装");
        assert!(reg.take(&token).is_some(), "首次取用应成功");
        assert!(reg.take(&token).is_none(), "token 必须一次性，防止重复安装");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn only_latest_pending_update_survives() {
        let reg = VerifiedUpdates::default();
        let (v1, d1) = verified_sample();
        let t1 = reg.insert(v1);
        let (v2, d2) = verified_sample();
        let t2 = reg.insert(v2);

        assert!(reg.take(&t1).is_none(), "旧 token 应失效，避免装到过期产物");
        assert!(reg.take(&t2).is_some(), "最新一次下载应可安装");

        let _ = std::fs::remove_dir_all(&d1);
        let _ = std::fs::remove_dir_all(&d2);
    }

    /// 清单里的 platform/arch 取值必须与编译目标一致，否则永远选不到产物
    #[test]
    fn platform_and_arch_match_manifest_values() {
        assert!(
            matches!(
                current_platform(),
                "windows" | "macos" | "linux" | "android"
            ),
            "未知平台: {}",
            current_platform()
        );
        assert!(!current_arch().is_empty());
    }
}

#[cfg(test)]
mod update_cache_tests {
    use super::remove_files_in;

    fn temp_dir() -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("felldl-update-cache-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn removes_only_regular_files_and_reports_bytes() {
        let dir = temp_dir();
        std::fs::create_dir_all(dir.join("keep")).unwrap();
        std::fs::write(dir.join("new.apk"), vec![0u8; 100]).unwrap();
        std::fs::write(dir.join("new.apk.part"), vec![0u8; 23]).unwrap();
        std::fs::write(dir.join("keep").join("inside.txt"), b"x").unwrap();

        assert_eq!(remove_files_in(&dir), 123, "应统计被删文件的总字节数");
        assert!(!dir.join("new.apk").exists(), "装完/放弃的更新包应被清理");
        assert!(!dir.join("new.apk.part").exists(), "半截包也应清理");
        assert!(
            dir.join("keep").join("inside.txt").exists(),
            "不是本模块创建的子目录不做递归删除"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_dir_is_not_an_error() {
        let missing = std::env::temp_dir().join(format!("felldl-none-{}", uuid::Uuid::new_v4()));
        assert_eq!(remove_files_in(&missing), 0);
    }
}

/// 「打开/定位」的准入判断：以前这些路径会被拼进 `cmd /C start`，文件名里一个 `&`
/// 就能改变命令含义。现在走原生接口，这里只负责存在性/类型/未下完的判断。
#[cfg(all(test, not(target_os = "android")))]
mod open_path_tests {
    use super::{check_path_ready, in_progress_part};

    fn temp_dir() -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("felldl-open-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// `& % 空格 括号 中文` 都是合法文件名字符，必须一路走到「可以打开」，
    /// 而不是被当成命令行片段拒绝或改写。
    #[test]
    fn accepts_names_with_shell_metacharacters() {
        let dir = temp_dir();
        let name = "a&b 100% (测试) 文件.txt";
        let p = dir.join(name);
        std::fs::write(&p, b"x").unwrap();

        assert!(
            check_path_ready(&p.to_string_lossy(), "打开").is_ok(),
            "含特殊字符的普通文件应允许打开"
        );
        assert_eq!(
            in_progress_part(&p),
            dir.join(format!("{name}.part")),
            "临时文件后缀必须原样保留文件名"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn refuses_unfinished_download() {
        let dir = temp_dir();
        let final_p = dir.join("movie & 100% (1).mp4");
        std::fs::write(&final_p, b"").unwrap();
        std::fs::write(in_progress_part(&final_p), b"x").unwrap();

        let err = check_path_ready(&final_p.to_string_lossy(), "打开").unwrap_err();
        assert!(
            err.contains("仍在下载"),
            "未下完应给出明确原因，实际：{err}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn accepts_directory_but_reports_missing() {
        let dir = temp_dir();
        let sub = dir.join("下载 & 目录");
        std::fs::create_dir_all(&sub).unwrap();
        assert!(
            check_path_ready(&sub.to_string_lossy(), "定位").is_ok(),
            "目录应允许定位"
        );

        let missing = dir.join("nope.bin");
        let err = check_path_ready(&missing.to_string_lossy(), "定位").unwrap_err();
        assert!(err.contains("路径不可用"), "路径不存在要直说，实际：{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// IPC 出口脱敏：webview 不该看到任务凭据的明文。
#[cfg(test)]
mod ipc_redaction_tests {
    use super::{redact_event, redact_tasks};
    use felldl_core::{EngineEvent, Task};

    fn task_with_secrets() -> Task {
        serde_json::from_value(serde_json::json!({
            "id": "ipc-redact-1",
            "url": "https://example.com/private.bin",
            "file_name": "private.bin",
            "save_dir": "/tmp",
            "save_path": "/tmp/private.bin",
            "state": "downloading",
            "segments": [
                { "index": 0, "start": 0, "end": 499, "done": 500 },
                { "index": 1, "start": 500, "end": 999, "done": 0 }
            ],
            "cookie": "session=secret",
            "username": "alice",
            "password": "hunter2"
        }))
        .unwrap()
    }

    #[test]
    fn snapshot_masks_cookie_and_password() {
        let out = redact_tasks(vec![task_with_secrets()]);
        assert_eq!(out[0].cookie.as_deref(), Some("***"));
        assert_eq!(out[0].password.as_deref(), Some("***"));
        // 用户名不是秘密（界面上要显示是谁在下载），必须保留
        assert_eq!(out[0].username.as_deref(), Some("alice"));
        assert_eq!(out[0].url, "https://example.com/private.bin");
    }

    #[test]
    fn task_updated_event_is_masked() {
        let ev = redact_event(&EngineEvent::TaskUpdated(task_with_secrets()));
        match ev {
            EngineEvent::TaskUpdated(t) => {
                assert_eq!(t.cookie.as_deref(), Some("***"));
                assert_eq!(t.password.as_deref(), Some("***"));
            }
            other => panic!("事件类型不该变：{other:?}"),
        }
    }

    #[test]
    fn active_task_keeps_segments_for_progress_ticks() {
        let out = redact_tasks(vec![task_with_secrets()]);
        assert_eq!(out[0].segments.len(), 2, "下载中要保留分片画并行刻度线");
    }

    #[test]
    fn terminal_task_drops_segments_to_shrink_payload() {
        for state in ["completed", "paused", "error", "queued", "scheduled"] {
            let mut t = task_with_secrets();
            t.state = serde_json::from_value(serde_json::json!(state)).unwrap();
            let out = redact_tasks(vec![t]);
            assert!(out[0].segments.is_empty(), "{state} 状态不该再传分片明细");
        }
    }

    #[test]
    fn no_secrets_stays_absent() {
        let mut t = task_with_secrets();
        t.cookie = None;
        t.password = None;
        let out = redact_tasks(vec![t]);
        assert_eq!(out[0].cookie, None, "没填凭据就不要凭空变成 ***");
        assert_eq!(out[0].password, None);
    }
}

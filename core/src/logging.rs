//! 轻量日志与崩溃记录
//!
//! 目标是「出问题时用户能把现场交回来」，而不是做一套可观测性平台：
//!
//! - 所有日志走 `log` 门面，默认 **warn** 级别落盘，开启开发模式后按设置
//!   记录 info / debug / trace，同时把同样的内容打到 stderr（安卓进 logcat）。
//! - 按天分文件 `felldl-YYYYMMDD.log`，单文件超过 4 MB 自动换序号文件，
//!   超过保留天数的旧文件在初始化时清掉。
//! - 写入前统一脱敏：token / 密码 / Cookie / Authorization / URL userinfo，
//!   以及调用方注册的已知密钥（如本地 API token）都会替换成 `***`。
//! - Rust panic 钩子会额外写 `crash-<时间>-<pid>.log`，包含版本、系统、
//!   崩溃位置、backtrace 和最近若干行日志。
//! - 内存里保留最近 400 行，供设置页的开发者面板直接查看，不必先找目录。
//!
//! 时间统一用 UTC（文件名、日志行、崩溃报告都带 `Z`），因为标准库拿不到
//! 可靠的本地时区偏移，宁可能看懂也不写错。
//!
//! 已知边界：只捕获 Rust 侧 panic。Android 的 JVM 异常、桌面端的系统级
//! 崩溃（例如驱动/库导致的段错误）不会进来；WebView 内的 JS 错误由前端
//! 主动上报，走 `dev_log` 命令。

use std::collections::VecDeque;
use std::fs;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::Once;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use parking_lot::{Mutex, RwLock};
use serde::Serialize;

/// 内存中保留的日志行数
const RING_CAP: usize = 400;
/// 单个日志文件的大小上限，超过就换下一个序号文件
const MAX_LOG_BYTES: u64 = 4 * 1024 * 1024;
/// 单个文件的最大连续序号（再大就从 2 覆盖最旧的）
const MAX_LOG_PARTS: u32 = 20;
/// 读取单个日志文件时的默认上限
pub const READ_LIMIT: u64 = 256 * 1024;

static INSTALLED: Once = Once::new();
static HOOKED: Once = Once::new();
/// log 级别：Error=1 Warn=2 Info=3 Debug=4 Trace=5
static LEVEL: AtomicU8 = AtomicU8::new(log::Level::Warn as u8);
static DEV: AtomicBool = AtomicBool::new(false);
static CONSOLE: AtomicBool = AtomicBool::new(false);
static KEEP_DAYS: AtomicU8 = AtomicU8::new(7);
static DIR: RwLock<Option<PathBuf>> = RwLock::new(None);
static RING: Mutex<VecDeque<String>> = Mutex::new(VecDeque::new());
/// 需要在日志里屏蔽的密钥（本地 API token 之类），空表示没有
static SECRET: RwLock<Option<String>> = RwLock::new(None);

/// 一个日志 / 崩溃文件
#[derive(Debug, Clone, Serialize)]
pub struct LogFile {
    pub name: String,
    pub size: u64,
    /// 最后修改时间（Unix 秒），供前端排序与展示
    pub modified: u64,
}

/// 当前日志配置快照，供开发者面板展示
#[derive(Debug, Clone, Serialize)]
pub struct LogStatus {
    pub dir: String,
    pub dev_mode: bool,
    /// 实际生效的级别（开发模式关闭时会降为 warn）
    pub level: String,
    /// 设置里期望的级别
    pub configured_level: String,
    pub keep_days: u32,
    pub files: Vec<LogFile>,
    pub crashes: Vec<LogFile>,
}

/// 把设置里的级别字符串转成级别，未知值按 warn 处理
pub fn level_from_str(s: &str) -> log::Level {
    match s.trim().to_ascii_lowercase().as_str() {
        "error" => log::Level::Error,
        "warn" | "warning" => log::Level::Warn,
        "info" => log::Level::Info,
        "debug" => log::Level::Debug,
        "trace" => log::Level::Trace,
        _ => log::Level::Warn,
    }
}

fn level_filter(l: log::Level) -> log::LevelFilter {
    match l {
        log::Level::Error => log::LevelFilter::Error,
        log::Level::Warn => log::LevelFilter::Warn,
        log::Level::Info => log::LevelFilter::Info,
        log::Level::Debug => log::LevelFilter::Debug,
        log::Level::Trace => log::LevelFilter::Trace,
    }
}

/// 初始化日志：目录、级别、保留天数，并安装 logger 与 panic 钩子。
///
/// 可重复调用（例如设置保存后再次应用），只有第一次会真正安装全局钩子。
pub fn init(dir: &Path, dev_mode: bool, level: &str, keep_days: u32) -> Result<()> {
    fs::create_dir_all(dir).with_context(|| format!("创建日志目录失败: {}", dir.display()))?;
    *DIR.write() = Some(dir.to_path_buf());
    KEEP_DAYS.store(keep_days.clamp(1, 30) as u8, Ordering::Relaxed);

    INSTALLED.call_once(|| {
        let logger = Box::new(Logger);
        if log::set_boxed_logger(logger).is_ok() {
            log::set_max_level(log::LevelFilter::Trace);
        }
    });

    // 只有开发模式才把同样的内容镜像到 stderr（安卓进 logcat）。
    // 普通用户不需要在终端里刷屏，文件里有就够了。
    CONSOLE.store(dev_mode, Ordering::Relaxed);
    configure(dev_mode, level);
    prune();
    log::info!(
        "日志已就绪 dir={} 级别={} 开发模式={} 保留={}天",
        dir.display(),
        level_tag(LEVEL.load(Ordering::Relaxed)),
        if dev_mode { "开" } else { "关" },
        KEEP_DAYS.load(Ordering::Relaxed)
    );
    Ok(())
}

/// 只把日志打到 stderr（CLI / MCP 用），不落盘、不装 panic 钩子。
///
/// 级别取 `FELLDL_LOG` 环境变量，默认 warn，和桌面端未开开发模式时一致。
pub fn init_console() {
    INSTALLED.call_once(|| {
        if log::set_boxed_logger(Box::new(Logger)).is_ok() {
            log::set_max_level(log::LevelFilter::Trace);
        }
        CONSOLE.store(true, Ordering::Relaxed);
    });
    let l = std::env::var("FELLDL_LOG")
        .map(|v| level_from_str(&v))
        .unwrap_or(log::Level::Warn);
    LEVEL.store(l as u8, Ordering::Relaxed);
    log::set_max_level(level_filter(l));
}

/// 应用设置里的日志级别。开发模式关闭时固定 warn，避免普通用户被日志占盘。
///
/// 返回实际生效的级别。
pub fn configure(dev_mode: bool, level: &str) -> log::Level {
    DEV.store(dev_mode, Ordering::Relaxed);
    let configured = level_from_str(level);
    let effective = if dev_mode {
        configured
    } else if configured > log::Level::Warn {
        log::Level::Warn
    } else {
        configured
    };
    LEVEL.store(effective as u8, Ordering::Relaxed);
    log::set_max_level(level_filter(effective));
    effective
}

/// 注册一个需要脱敏的密钥（例如本地 API token）
pub fn set_secret(secret: &str) {
    let s = secret.trim();
    *SECRET.write() = if s.is_empty() {
        None
    } else {
        Some(s.to_string())
    };
}

/// 当前日志目录
pub fn dir() -> Option<PathBuf> {
    DIR.read().clone()
}

/// 当前实际生效的级别
pub fn current_level() -> log::Level {
    match LEVEL.load(Ordering::Relaxed) {
        1 => log::Level::Error,
        3 => log::Level::Info,
        4 => log::Level::Debug,
        5 => log::Level::Trace,
        _ => log::Level::Warn,
    }
}

fn level_tag(level: u8) -> &'static str {
    match level {
        1 => "ERROR",
        3 => "INFO",
        4 => "DEBUG",
        5 => "TRACE",
        _ => "WARN",
    }
}

fn tag_of(level: log::Level) -> &'static str {
    match level {
        log::Level::Error => "ERROR",
        log::Level::Warn => "WARN",
        log::Level::Info => "INFO",
        log::Level::Debug => "DEBUG",
        log::Level::Trace => "TRACE",
    }
}

struct Logger;

impl log::Log for Logger {
    fn enabled(&self, metadata: &log::Metadata) -> bool {
        (metadata.level() as u8) <= LEVEL.load(Ordering::Relaxed)
    }

    fn log(&self, record: &log::Record) {
        if !self.enabled(record.metadata()) {
            return;
        }
        emit(
            record.level(),
            record.target(),
            &format!("{}", record.args()),
        );
    }

    fn flush(&self) {}
}

fn emit(level: log::Level, target: &str, msg: &str) {
    let line = format!(
        "{} {:5} {}: {}",
        iso_now(),
        tag_of(level),
        target,
        redact(msg)
    );
    push_ring(&line);
    if CONSOLE.load(Ordering::Relaxed) {
        // 这里必须直接写 stderr：用 log 宏会再次进入 emit 造成递归
        eprintln!("{line}");
    }
    if let Err(e) = append(&line) {
        // 日志写不进去也不能反过来把调用方搞崩，只提示到 stderr
        eprintln!("[log] 写入日志失败: {e}");
    }
}

fn push_ring(line: &str) {
    let mut ring = RING.lock();
    ring.push_back(line.to_string());
    while ring.len() > RING_CAP {
        ring.pop_front();
    }
}

/// 把一行追加到当天的文件；超限时换序号文件
fn append(line: &str) -> Result<()> {
    let Some(dir) = dir() else {
        return Ok(());
    };
    let (y, m, d, _, _, _) = utc_parts(now_secs());
    let ymd = format!("{y:04}{m:02}{d:02}");
    let mut path = dir.join(format!("felldl-{ymd}.log"));
    let mut part = 1;
    while fs::metadata(&path).map(|m| m.len()).unwrap_or(0) >= MAX_LOG_BYTES {
        part += 1;
        if part > MAX_LOG_PARTS {
            part = 2;
        }
        path = dir.join(format!("felldl-{ymd}-{part}.log"));
        // 序号 2 已经写满就覆盖它，保证不会无限建文件
        if part == 2 && fs::metadata(&path).map(|m| m.len()).unwrap_or(0) >= MAX_LOG_BYTES {
            let _ = fs::remove_file(&path);
        }
    }
    let mut f = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .with_context(|| format!("打开日志文件失败: {}", path.display()))?;
    f.write_all(line.as_bytes())?;
    f.write_all(b"\n")?;
    Ok(())
}

/// 删除超过保留天数的日志与崩溃文件
fn prune() {
    let Some(dir) = dir() else {
        return;
    };
    let days = KEEP_DAYS.load(Ordering::Relaxed) as u64;
    let cutoff = now_secs().saturating_sub(days.max(1) * 86_400);
    let Ok(entries) = fs::read_dir(&dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if !(name.starts_with("felldl-") || name.starts_with("crash-")) || !name.ends_with(".log") {
            continue;
        }
        let Some(modified) = entry
            .metadata()
            .ok()
            .and_then(|m| m.modified().ok())
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
        else {
            continue;
        };
        if modified < cutoff {
            let _ = fs::remove_file(entry.path());
        }
    }
}

/// 最近 `limit` 行（含本次进程启动前的内存记录不存在，只有进程内的）
pub fn tail(limit: usize) -> Vec<String> {
    let ring = RING.lock();
    let skip = ring.len().saturating_sub(limit);
    ring.iter().skip(skip).cloned().collect()
}

/// 列出日志文件（新→旧）
pub fn files() -> Vec<LogFile> {
    list("felldl-")
}

/// 列出崩溃报告（新→旧）
pub fn crashes() -> Vec<LogFile> {
    list("crash-")
}

fn list(prefix: &str) -> Vec<LogFile> {
    let Some(dir) = dir() else {
        return Vec::new();
    };
    let Ok(entries) = fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut out: Vec<LogFile> = entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().to_string();
            if !name.starts_with(prefix) || !name.ends_with(".log") {
                return None;
            }
            let meta = entry.metadata().ok()?;
            let modified = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_secs())
                .unwrap_or(0);
            Some(LogFile {
                name,
                size: meta.len(),
                modified,
            })
        })
        .collect();
    out.sort_by(|a, b| b.modified.cmp(&a.modified));
    out
}

/// 读取日志文件尾部。文件名必须是本模块列出的形状，防止路径穿越。
pub fn read(name: &str, max_bytes: u64) -> Result<String> {
    let name = name.trim();
    if !(name.starts_with("felldl-") || name.starts_with("crash-"))
        || !name.ends_with(".log")
        || name.contains('/')
        || name.contains('\\')
        || name.contains("..")
    {
        anyhow::bail!("非法的日志文件名");
    }
    let Some(dir) = dir() else {
        anyhow::bail!("日志目录未初始化");
    };
    let path = dir.join(name);
    let mut f =
        fs::File::open(&path).with_context(|| format!("打开日志失败: {}", path.display()))?;
    let len = f.metadata()?.len();
    let limit = max_bytes.clamp(1, 8 * 1024 * 1024);
    let mut truncated = false;
    if len > limit {
        f.seek(SeekFrom::Start(len - limit))?;
        truncated = true;
    }
    let mut buf = Vec::new();
    f.read_to_end(&mut buf)?;
    let mut text = String::from_utf8_lossy(&buf).to_string();
    if truncated {
        // 从中间截断时第一行多半是半截，直接丢掉
        if let Some(pos) = text.find('\n') {
            text.drain(..=pos);
        }
        text.insert_str(0, "…（只显示末尾部分）\n");
    }
    Ok(text)
}

/// 删除全部日志与崩溃文件，返回删除数量
pub fn clear() -> Result<usize> {
    let Some(dir) = dir() else {
        anyhow::bail!("日志目录未初始化");
    };
    let mut n = 0;
    for f in files().into_iter().chain(crashes()) {
        if fs::remove_file(dir.join(&f.name)).is_ok() {
            n += 1;
        }
    }
    RING.lock().clear();
    Ok(n)
}

/// 当前状态快照（给设置页的开发者面板）
pub fn status(dev_mode: bool, configured_level: &str) -> LogStatus {
    LogStatus {
        dir: dir().map(|d| d.display().to_string()).unwrap_or_default(),
        dev_mode,
        level: tag_of(current_level()).to_ascii_lowercase(),
        configured_level: configured_level.to_string(),
        keep_days: KEEP_DAYS.load(Ordering::Relaxed) as u32,
        files: files(),
        crashes: crashes(),
    }
}

/// 拼一份可直接贴进 issue 的诊断文本：环境信息 + 最近日志 + 各文件尾部
pub fn bundle_text(extra: &[(&str, String)]) -> String {
    let mut out = String::new();
    out.push_str("# Felldl 诊断信息\n");
    out.push_str(&format!("生成时间(UTC): {}\n", iso_now()));
    out.push_str(&format!("版本: {}\n", env!("CARGO_PKG_VERSION")));
    out.push_str(&format!(
        "系统: {} / {}\n",
        std::env::consts::OS,
        std::env::consts::ARCH
    ));
    out.push_str(&format!(
        "日志级别: {}（开发模式 {}）\n",
        tag_of(current_level()),
        if DEV.load(Ordering::Relaxed) {
            "开"
        } else {
            "关"
        }
    ));
    out.push_str(&format!(
        "日志目录: {}\n",
        dir().map(|d| d.display().to_string()).unwrap_or_default()
    ));
    for (k, v) in extra {
        out.push_str(&format!("{k}: {v}\n"));
    }

    out.push_str("\n## 最近日志（内存缓冲）\n");
    let recent = tail(RING_CAP);
    if recent.is_empty() {
        out.push_str("（无）\n");
    } else {
        for line in &recent {
            out.push_str(line);
            out.push('\n');
        }
    }

    for (title, list) in [("日志文件", files()), ("崩溃报告", crashes())] {
        for f in list {
            out.push_str(&format!("\n## {title}: {} ({} 字节)\n", f.name, f.size));
            match read(&f.name, READ_LIMIT) {
                Ok(text) => {
                    out.push_str(&redact(&text));
                    if !text.ends_with('\n') {
                        out.push('\n');
                    }
                }
                Err(e) => out.push_str(&format!("（读取失败: {e:#}）\n")),
            }
        }
    }
    redact(&out)
}

/// 安装 panic 钩子：崩溃时把现场写成独立文件
pub fn install_panic_hook(app_note: &str) {
    let note = app_note.to_string();
    HOOKED.call_once(|| {
        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            let report = crash_report(&note, info);
            // 钩子里不能用会阻塞的锁：可能正是在持锁时 panic 的
            let dir = DIR.try_read().and_then(|guard| match &*guard {
                Some(p) => Some(p.clone()),
                None => None,
            });
            if let Some(dir) = dir {
                let _ = fs::create_dir_all(&dir);
                let (y, mo, d, h, mi, s) = utc_parts(now_secs());
                let name = format!(
                    "crash-{y:04}{mo:02}{d:02}-{h:02}{mi:02}{s:02}-{}.log",
                    std::process::id()
                );
                let _ = fs::write(dir.join(&name), report.as_bytes());
                if let Some(mut ring) = RING.try_lock() {
                    ring.push_back(format!("{} PANIC 崩溃报告已写入 {name}", iso_now()));
                    while ring.len() > RING_CAP {
                        ring.pop_front();
                    }
                }
            }
            // 保留默认行为（stderr / 安卓 logcat），再按原逻辑 abort
            prev(info);
        }));
    });
}

fn crash_report(note: &str, info: &std::panic::PanicHookInfo<'_>) -> String {
    let thread = std::thread::current();
    let tname = thread.name().unwrap_or("unnamed").to_string();
    let location = info
        .location()
        .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
        .unwrap_or_else(|| "未知".to_string());
    let payload = if let Some(s) = info.payload().downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = info.payload().downcast_ref::<String>() {
        s.clone()
    } else {
        "（非字符串 panic payload）".to_string()
    };
    let bt = std::backtrace::Backtrace::force_capture();

    let mut out = String::new();
    out.push_str("# Felldl 崩溃报告\n");
    out.push_str(&format!("时间(UTC): {}\n", iso_now()));
    out.push_str(&format!("版本: {}\n", env!("CARGO_PKG_VERSION")));
    out.push_str(&format!("构建: {}\n", note));
    out.push_str(&format!(
        "系统: {} / {}\n",
        std::env::consts::OS,
        std::env::consts::ARCH
    ));
    out.push_str(&format!("进程: {}\n", std::process::id()));
    out.push_str(&format!("线程: {tname}\n"));
    out.push_str(&format!("位置: {location}\n"));
    out.push_str(&format!("消息: {}\n", redact(&payload)));
    out.push_str("\n## Backtrace\n");
    out.push_str(&redact(&bt.to_string()));
    out.push_str("\n## 最近日志\n");
    let recent: Vec<String> = RING
        .try_lock()
        .map(|r| r.iter().cloned().collect())
        .unwrap_or_default();
    if recent.is_empty() {
        out.push_str("（无）\n");
    } else {
        for line in recent {
            out.push_str(&line);
            out.push('\n');
        }
    }
    redact(&out)
}

/// 脱敏：已知密钥、`key=value` / `key: value` 形式的敏感字段、Bearer、URL userinfo
pub fn redact(s: &str) -> String {
    if s.is_empty() {
        return String::new();
    }
    let mut out = s.to_string();
    if let Some(secret) = SECRET.read().as_deref() {
        if !secret.is_empty() && out.contains(secret) {
            out = out.replace(secret, "***");
        }
    }

    // 逐字符扫描：只在「敏感键 + 分隔符」后把值替换掉，尽量不动其余文本
    let keys = [
        "token",
        "api_token",
        "password",
        "passwd",
        "pwd",
        "secret",
        "authorization",
        "auth",
        "cookie",
        "set-cookie",
        "apikey",
        "api_key",
    ];
    let bytes = out.as_bytes();
    let lower = out.to_ascii_lowercase();
    let mut ranges: Vec<(usize, usize)> = Vec::new();
    for key in keys {
        let mut from = 0;
        while let Some(pos) = lower[from..].find(key) {
            let start = from + pos;
            let end = start + key.len();
            // 键必须从词边界开始，避免命中 "mytokenx" 之类
            let boundary_ok = start == 0
                || !(lower.as_bytes()[start - 1] as char).is_ascii_alphanumeric()
                    && lower.as_bytes()[start - 1] != b'_';
            if boundary_ok {
                let mut i = end;
                while i < bytes.len() && (bytes[i] == b' ' || bytes[i] == b'\t') {
                    i += 1;
                }
                if i < bytes.len() && (bytes[i] == b'=' || bytes[i] == b':') {
                    let mut v = i + 1;
                    if v < bytes.len() && bytes[v] == b' ' {
                        v += 1;
                    }
                    let mut ve = v;
                    while ve < bytes.len() {
                        let c = bytes[ve];
                        if c == b' '
                            || c == b'\t'
                            || c == b'\n'
                            || c == b'\r'
                            || c == b','
                            || c == b';'
                            || c == b'"'
                            || c == b'\''
                            || c == b'&'
                        {
                            break;
                        }
                        ve += 1;
                    }
                    if ve > v {
                        ranges.push((v, ve));
                    }
                }
            }
            from = end;
        }
    }
    // "Bearer xxxxx" 也一并遮掉
    let mut from = 0;
    while let Some(pos) = lower[from..].find("bearer ") {
        let v = from + pos + "bearer ".len();
        let mut ve = v;
        while ve < bytes.len() && !bytes[ve].is_ascii_whitespace() {
            ve += 1;
        }
        if ve > v {
            ranges.push((v, ve));
        }
        from = v;
    }
    // scheme://user:pass@host
    let mut from = 0;
    while let Some(pos) = out[from..].find("://") {
        let at_start = from + pos + 3;
        let rest = &out[at_start..];
        let host_end = rest
            .find(|c: char| c == '/' || c == ' ' || c == '"' || c == '\'' || c == '\n')
            .unwrap_or(rest.len());
        let host = &rest[..host_end];
        if let Some(at) = host.rfind('@') {
            let userinfo = &host[..at];
            if userinfo.contains(':') {
                let mut v = at_start;
                while v < at_start + at && bytes[v] != b':' {
                    v += 1;
                }
                if v < at_start + at {
                    ranges.push((v + 1, at_start + at));
                }
            }
        }
        from = at_start;
    }

    if ranges.is_empty() {
        return out;
    }
    // 从后往前替换，避免下标漂移
    ranges.sort_by(|a, b| b.0.cmp(&a.0));
    ranges.dedup();
    for (a, b) in ranges {
        if a < b && b <= out.len() {
            out.replace_range(a..b, "***");
        }
    }
    out
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// UTC 时间戳 → (年, 月, 日, 时, 分, 秒)，纯整数换算，不引入时间库
fn utc_parts(secs: u64) -> (i64, u32, u32, u32, u32, u32) {
    let days = (secs / 86_400) as i64;
    let rem = (secs % 86_400) as u32;
    let (y, m, d) = civil_from_days(days);
    (y, m, d, rem / 3600, (rem % 3600) / 60, rem % 60)
}

/// Howard Hinnant 的 civil_from_days：从 1970-01-01 起的天数换算公历日期
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// `2026-12-02T03:15:09Z`
pub fn iso_now() -> String {
    let (y, mo, d, h, mi, s) = utc_parts(now_secs());
    format!("{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}:{s:02}Z")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 日志状态是进程级全局的：这些用例必须串行，否则一个用例的 clear()
    /// 会把另一个正在读文件的用例的文件删掉（表现为随机失败）。
    static SERIAL: Mutex<()> = Mutex::new(());

    fn serial() -> parking_lot::MutexGuard<'static, ()> {
        SERIAL.lock()
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("felldl-log-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn redacts_sensitive_values() {
        let cases = [
            ("token=abcdef123", "abcdef123"),
            ("api_token: zzz", "zzz"),
            ("Authorization: Bearer sk-123456", "sk-123456"),
            ("password=hunter2 rest", "hunter2"),
            ("Cookie: sid=abc; other=1", "sid=abc"),
            ("https://user:pass@example.com/a", "pass"),
        ];
        for (input, secret) in cases {
            let out = redact(input);
            assert!(!out.contains(secret), "未脱敏: {input} → {out}");
        }
        // 普通文本不该被误伤
        let plain = "下载 https://example.com/file.bin 完成，大小 1024";
        assert_eq!(redact(plain), plain);
        let dns = "https://doh.lwcat.cn/dns-query";
        assert_eq!(redact(dns), dns);
    }

    #[test]
    fn redacts_registered_secret() {
        let _g = serial();
        set_secret("s3cr3t-value");
        let out = redact("请求失败: token 为 s3cr3t-value 已拒绝");
        assert!(!out.contains("s3cr3t-value"));
        set_secret("");
    }

    #[test]
    fn level_parsing() {
        assert_eq!(level_from_str("debug"), log::Level::Debug);
        assert_eq!(level_from_str(" TRACE "), log::Level::Trace);
        assert_eq!(level_from_str("nonsense"), log::Level::Warn);
    }

    #[test]
    fn dev_mode_off_caps_level_at_warn() {
        let _g = serial();
        assert_eq!(configure(false, "trace"), log::Level::Warn);
        assert_eq!(configure(true, "trace"), log::Level::Trace);
        assert_eq!(configure(false, "error"), log::Level::Error);
        // 还原默认，避免影响其它测试
        configure(false, "warn");
    }

    #[test]
    fn writes_and_reads_back() {
        let _g = serial();
        let dir = temp_dir("rw");
        init(&dir, true, "info", 3).unwrap();
        log::info!("hello 日志 {}", 42);
        let all: String = files()
            .iter()
            .map(|f| read(&f.name, READ_LIMIT).unwrap())
            .collect();
        assert!(all.contains("hello 日志 42"), "日志未落盘: {all}");
        assert!(all.contains("INFO"));
        assert!(tail(10).iter().any(|l| l.contains("hello 日志 42")));
        // 非法文件名必须拒绝
        assert!(read("../etc/passwd", 100).is_err());
        assert!(read("felldl-20260101.log/../../x", 100).is_err());
        assert!(clear().unwrap() >= 1);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn bundle_has_header_and_recent_lines() {
        let _g = serial();
        let dir = temp_dir("bundle");
        init(&dir, true, "debug", 3).unwrap();
        log::info!("bundle-probe");
        let text = bundle_text(&[("测试字段", "值".to_string())]);
        assert!(text.starts_with("# Felldl 诊断信息"));
        assert!(text.contains("bundle-probe"));
        assert!(text.contains("测试字段: 值"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn utc_conversion_matches_known_dates() {
        assert_eq!(utc_parts(0), (1970, 1, 1, 0, 0, 0));
        // 2026-12-02T03:15:09Z
        assert_eq!(utc_parts(1_796_181_309), (2026, 12, 2, 3, 15, 9));
        // 闰日
        assert_eq!(utc_parts(1_709_164_800), (2024, 2, 29, 0, 0, 0));
    }

    #[test]
    fn panic_hook_writes_crash_report() {
        let _g = serial();
        let dir = temp_dir("panic");
        init(&dir, true, "debug", 7).unwrap();
        install_panic_hook("test-build");
        // 默认钩子会把 panic 信息打到 stderr，这里只是为了验证文件，不隐藏它
        let caught = std::panic::catch_unwind(|| panic!("boom-crash-probe"));
        assert!(caught.is_err());
        let crashes = self::crashes();
        assert!(!crashes.is_empty(), "没有生成崩溃报告");
        let text = read(&crashes[0].name, READ_LIMIT).unwrap();
        assert!(text.starts_with("# Felldl 崩溃报告"));
        assert!(
            text.contains("boom-crash-probe"),
            "报告缺少 panic 信息: {text}"
        );
        assert!(text.contains("test-build"));
        assert!(text.contains("Backtrace"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_truncates_from_tail() {
        let _g = serial();
        let dir = temp_dir("tail");
        init(&dir, true, "info", 3).unwrap();
        for i in 0..200 {
            log::info!("line-{i}-{}", "x".repeat(40));
        }
        let f = files().first().cloned().expect("应至少有一个日志文件");
        let text = read(&f.name, 2_000).unwrap();
        assert!(text.starts_with("…（只显示末尾部分）"));
        assert!(text.len() < 4_000);
        let _ = fs::remove_dir_all(&dir);
    }
}

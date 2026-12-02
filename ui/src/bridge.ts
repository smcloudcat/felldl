/**
 * Tauri 桥接层
 *
 * 所有与 Rust 通信的地方都集中在这里，方便：
 *   1. 开发时在没有 Tauri 环境（纯浏览器）下也能跑，用假数据预览界面
 *   2. 换实现时只改这一处
 */
import type {
  AddTaskRequest,
  BatchReport,
  DevStatus,
  GrabStatus,
  Settings,
  Task,
  TaskPage,
  TaskStats,
  UpdateInfo,
  PageAnalysis,
} from "./types";

type UnlistenFn = () => void;

interface EngineEvent {
  type:
    | "taskUpdated"
    | "taskProgress"
    | "taskRemoved"
    | "settingsUpdated"
    | "grabStatus"
    | "notice";
  payload: any;
}

const isTauri = typeof window !== "undefined" && "__TAURI_INTERNALS__" in window;

let invokeImpl: (cmd: string, args?: any) => Promise<any>;
let listenImpl: <T>(evt: string, cb: (e: { payload: T }) => void) => Promise<UnlistenFn>;

if (isTauri) {
  const mod = await import("@tauri-apps/api/core");
  const ev = await import("@tauri-apps/api/event");
  invokeImpl = mod.invoke;
  listenImpl = ev.listen as any;
} else {
  // ── 浏览器预览模式：内存假数据 ──
  const { mockEngine } = await import("./mock");
  invokeImpl = mockEngine.invoke;
  listenImpl = mockEngine.listen as any;
}

export const invoke = invokeImpl;
export const listen = listenImpl;
export const runningInTauri = isTauri;

// ───────────────────────── 命令封装 ─────────────────────────

export const api = {
  listTasks: (opts?: { filter?: string; category?: string | null; offset?: number; limit?: number }) =>
    invoke("list_tasks", {
      filter: opts?.filter ?? "all",
      category: opts?.category ?? null,
      offset: opts?.offset ?? 0,
      limit: opts?.limit ?? 80,
    }) as Promise<TaskPage>,
  taskStats: () => invoke("task_stats") as Promise<TaskStats>,
  getSettings: () => invoke("get_settings") as Promise<Settings>,

  addTask: (req: AddTaskRequest) => invoke("add_task", { req }) as Promise<string>,

  /** 批量添加（多行 URL） */
  addTasks: (reqs: AddTaskRequest[]) =>
    invoke("add_tasks", { reqs }) as Promise<{ id: string; ok: boolean; error?: string }[]>,

  pause: (id: string) => invoke("pause_task", { id }) as Promise<void>,
  resume: (id: string) => invoke("resume_task", { id }) as Promise<void>,
  remove: (id: string, deleteFile = false) =>
    invoke("remove_task", { id, deleteFile }) as Promise<void>,
  clearCompleted: () => invoke("clear_completed") as Promise<void>,
  pauseAll: () => invoke("pause_all") as Promise<void>,
  resumeAll: () => invoke("resume_all") as Promise<void>,

  /**
   * 批量暂停 / 继续 / 删除。
   *
   * 返回逐条明细：部分失败不会让整批回滚，也不会只报「操作失败」。
   * `retry` 与 `resume` 在引擎侧是同一条路径（重试就是把错误任务重新拉起来）。
   */
  batch: (
    action: "pause" | "resume" | "retry" | "remove",
    ids: string[],
    deleteFile = false
  ) => invoke("batch_tasks", { action, ids, deleteFile }) as Promise<BatchReport>,

  updateSettings: (s: Settings) => invoke("update_settings", { settings: s }) as Promise<Settings>,

  openFile: (path: string) => invoke("open_file", { path }) as Promise<void>,
  showInFolder: (path: string) => invoke("show_in_folder", { path }) as Promise<void>,
  pickFolder: () => invoke("pick_folder") as Promise<string | null>,

  getApiInfo: () =>
    invoke("get_api_info") as Promise<{ port: number; token: string; running: boolean }>,
  // force=true 时忽略本地缓存直接问 GitHub（带 ETag，内容没变不消耗配额）
  checkUpdate: (force?: boolean) =>
    invoke("check_update", { force: force ?? false }) as Promise<UpdateInfo>,
  openUrl: (url: string) => invoke("open_url", { url }) as Promise<void>,
  appVersion: () => invoke("app_version") as Promise<string>,

  // 安卓存储：「所有文件访问」状态 / 申请授权 / 目录可写性自检
  allFilesAccess: () => invoke("all_files_access") as Promise<AllFilesAccess>,
  requestAllFilesAccess: () => invoke("request_all_files_access") as Promise<AllFilesAccess>,
  dirWritable: (path: string) => invoke("dir_writable", { path }) as Promise<boolean>,

  // 安卓更新：是否允许「安装未知应用」/ 打开对应设置页
  canInstallPackages: () => invoke("can_install_packages") as Promise<boolean>,
  openInstallPermissionSettings: () =>
    invoke("open_install_permission_settings") as Promise<void>,

  // 应用内直接更新：URL 与文件名都来自签名清单，前端不传（也就无法被诱导下载别的）
  // 下载进度走 update://progress 事件；返回一次性 token，applyUpdate 只接受 token
  downloadUpdate: () => invoke("download_update") as Promise<string>,
  applyUpdate: (token: string) => invoke("apply_update", { token }) as Promise<string>,
  // 仅 debug 安卓构建：安装 cache/debug-updates 下最新的 APK。
  // 用于在发布前真机验证「授权引导 → 校验 → 安装器 → 版本变化」整条链路；
  // release 构建里同名命令只会返回 install.unsupported。
  debugInstallStagedUpdate: () => invoke("debug_install_staged_update") as Promise<string>,
  // 当前构建是否具备调试能力（release 里恒为 false，按钮据此显示/隐藏）
  debugCapabilities: () =>
    invoke("debug_capabilities") as Promise<{ staged_install: boolean }>,
  setTaskSpeedLimit: (id: string, limit: number) =>
    invoke("set_task_speed_limit", { id, limit }) as Promise<void>,

  // 网页抓取 / 嗅探 / HLS
  analyzeUrl: (url: string, referer?: string) =>
    invoke("analyze_url", { url, referer: referer || null }) as Promise<PageAnalysis>,
  grabSite: (opts: {
    url: string;
    save_dir: string;
    max_depth: number;
    max_pages: number;
    include_assets: boolean;
  }) => invoke("grab_site", opts) as Promise<string>,
  cancelGrab: (jobId: string) => invoke("cancel_grab", { jobId }) as Promise<boolean>,
  /** 当前还在跑的抓取任务：重新进入抓取页时用它恢复显示（事件不补发） */
  grabJobs: () => invoke("grab_jobs") as Promise<GrabStatus[]>,
  downloadHls: (url: string, saveDir?: string, fileName?: string) =>
    invoke("download_hls", {
      url,
      save_dir: saveDir || null,
      file_name: fileName || null,
    }) as Promise<string>,

  // 本机网络接口 IP 列表（绑定接口用）
  listInterfaces: () => invoke("list_interfaces") as Promise<string[]>,

  // 用指定 DNS 服务器（IP / tcp:// / DoH https://）解析域名（设置页测试用）
  testDns: (servers: string, host: string, proxy?: string, bindIp?: string) =>
    invoke("test_dns", { servers, host, proxy, bindIp }) as Promise<string[]>,

  // ── 开发者 / 日志 ──
  /** 日志目录、文件列表与崩溃报告（设置页开发者面板） */
  devStatus: () => invoke("dev_status") as Promise<DevStatus>,
  /** 最近若干行日志（内存缓冲，进程重启即清空） */
  devTail: (limit?: number) => invoke("dev_tail", { limit }) as Promise<string[]>,
  /** 读取某个日志 / 崩溃文件的尾部 */
  devReadLog: (name: string, maxBytes?: number) =>
    invoke("dev_read_log", { name, maxBytes }) as Promise<string>,
  /** 清空全部日志与崩溃文件，返回删除数量 */
  devClearLogs: () => invoke("dev_clear_logs") as Promise<number>,
  /** 打开日志目录，返回目录路径 */
  devOpenLogDir: () => invoke("dev_open_log_dir") as Promise<string>,
  /** 导出诊断包，返回文件路径 */
  devExportBundle: () => invoke("dev_export_bundle") as Promise<string>,
  /** 前端错误上报 */
  devLog: (level: string, message: string, source?: string) =>
    invoke("dev_log", { level, message, source }) as Promise<void>,

  // 自定义背景图：图片以 base64 传后端落盘，读取时返回 data URL
  saveBackground: (data: string, ext: string) =>
    invoke("save_background", { data, ext }) as Promise<string>,
  readBackground: (path: string) => invoke("read_background", { path }) as Promise<string>,
  clearBackground: () => invoke("clear_background") as Promise<void>,
};

/** 订阅引擎事件 */
export function subscribe(cb: (e: EngineEvent) => void): Promise<UnlistenFn> {
  return listen<EngineEvent>("engine://event", (evt) => cb(evt.payload));
}

/**
 * 安卓「所有文件访问」三态。
 *
 * 这个权限是 Android 11（API 30）才有的，而应用 minSdk 是 24，所以不能用布尔：
 * - `granted`：已授权；
 * - `denied`：有这个开关但没开，可以引导用户去系统设置；
 * - `na`：系统没有这个开关，别显示授权按钮，也别报「缺少权限」——那时唯一的判据是目录能不能写。
 */
export type AllFilesAccess = "granted" | "denied" | "na";

export interface UpdateProgress {
  downloaded: number;
  total: number;
  percent: number;
}

/**
 * 事件断流信号：后端广播缓冲溢出、丢了 `dropped` 条事件。
 * 丢掉的事件不会补发，收到后必须重新拉一次任务快照。
 */
export function subscribeResync(cb: (dropped: number) => void): Promise<UnlistenFn> {
  return listen<number>("engine://resync", (evt) => cb(evt.payload));
}

/** 订阅更新包下载进度 */
export function subscribeUpdateProgress(
  cb: (p: UpdateProgress) => void
): Promise<UnlistenFn> {
  return listen<UpdateProgress>("update://progress", (evt) => cb(evt.payload));
}

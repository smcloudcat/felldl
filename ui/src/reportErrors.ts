/**
 * 前端错误上报
 *
 * WebView 里的异常不会让 Rust 进程崩溃，但「点一下没反应」「白屏」这类问题
 * 往往就是它引起的，而控制台内容在用户手机上根本看不到。这里把
 * `window.onerror`、未处理的 Promise 拒绝和 React 渲染错误统一转给后端，
 * 由 `dev_log` 写进同一份日志（后端会限流，重复的错误不会刷屏）。
 *
 * 只在 Tauri 环境启用：纯浏览器预览时 `api.devLog` 是空实现，调用也不会出错，
 * 但没必要为预览模式制造噪音。
 */
import { api, runningInTauri } from "./bridge";

function report(level: string, message: string, source: string) {
  if (!runningInTauri) return;
  void api.devLog(level, message, source).catch(() => {
    /* 上报失败就算了，不能因为日志把界面再搞崩一次 */
  });
}

function describe(err: unknown): string {
  if (err instanceof Error) {
    return `${err.name}: ${err.message}${
      err.stack ? `\n${err.stack.split("\n").slice(0, 8).join("\n")}` : ""
    }`;
  }
  if (typeof err === "string") return err;
  try {
    return JSON.stringify(err);
  } catch {
    return String(err);
  }
}

export function installErrorReporting() {
  if (!runningInTauri) return;

  window.addEventListener("error", (ev) => {
    const where = ev.filename
      ? `${ev.filename}:${ev.lineno}:${ev.colno}`
      : "unknown";
    report(
      "error",
      `${ev.message || "脚本错误"} @ ${where}`,
      "window.onerror",
    );
  });

  window.addEventListener("unhandledrejection", (ev) => {
    report("error", describe(ev.reason), "unhandledrejection");
  });

  report("info", "前端已启动", "ui");
}

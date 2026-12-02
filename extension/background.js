/**
 * Felldl 下载接管 — MV3 background
 *
 * 网站权限按用户明确授权的站点逐个申请。未选入自动接管白名单、未获授权，
 * 或 Felldl/API 不可用时，都不取消浏览器原生下载。
 */

const DEFAULT_PORT = 8899;
const CONTENT_SCRIPT_ID = "felldl-selection-tools";
const warnedUnauthorizedHosts = new Set();

async function getConfig() {
  return chrome.storage.local.get({
    enabled: false,
    port: DEFAULT_PORT,
    token: "",
    minSize: 0,
    skipExts: "",
    allowDomains: "",
  });
}

function parseHttpUrl(url) {
  try {
    const parsed = new URL(url);
    if (parsed.protocol !== "http:" && parsed.protocol !== "https:") return null;
    if (/^(127\.0\.0\.1|localhost|\[::1\])$/i.test(parsed.hostname)) return null;
    return parsed;
  } catch {
    return null;
  }
}

function hostPermissionPattern(url) {
  const parsed = parseHttpUrl(url);
  return parsed ? `${parsed.protocol}//${parsed.hostname}/*` : null;
}

async function hasHostPermission(url) {
  const pattern = hostPermissionPattern(url);
  if (!pattern) return false;
  try {
    return await chrome.permissions.contains({ origins: [pattern] });
  } catch {
    return false;
  }
}

function allowlistedHost(url, cfg) {
  const parsed = parseHttpUrl(url);
  if (!parsed) return false;
  const hosts = String(cfg.allowDomains || "")
    .split(",")
    .map((host) => host.trim().toLowerCase())
    .filter(Boolean);
  return hosts.includes(parsed.hostname.toLowerCase());
}

/** 判断下载是否被用户列入自动接管白名单（权限另行检查）。 */
function shouldTakeOver(url, cfg) {
  if (!cfg.enabled || !allowlistedHost(url, cfg)) return false;
  const parsed = parseHttpUrl(url);
  if (!parsed) return false;
  if (cfg.skipExts?.trim()) {
    const exts = cfg.skipExts.split(",").map((s) => s.trim().toLowerCase().replace(/^\./, "")).filter(Boolean);
    if (exts.some((ext) => parsed.pathname.toLowerCase().endsWith(`.${ext}`))) return false;
  }
  return true;
}

async function cookiesFor(url) {
  if (!(await hasHostPermission(url))) {
    throw new Error("此网站尚未授权，未读取 Cookie");
  }
  const list = await chrome.cookies.getAll({ url });
  return list.map((cookie) => `${cookie.name}=${cookie.value}`).join("; ");
}

async function sendToFelldl(item, cfg) {
  const cookie = await cookiesFor(item.url);
  const body = {
    url: item.url,
    referer: item.referrer || undefined,
    cookie: cookie || undefined,
    file_name: item.filename || undefined,
    headers: { "User-Agent": "Mozilla/5.0" },
  };
  const resp = await fetch(`http://127.0.0.1:${cfg.port}/add?token=${encodeURIComponent(cfg.token)}`, {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify(body),
  });
  if (!resp.ok) {
    const text = await resp.text().catch(() => "");
    throw new Error(`API ${resp.status}: ${text.slice(0, 120)}`);
  }
  const data = await resp.json();
  if (!data.ok) throw new Error(data.error || "未知错误");
  return data.id;
}

async function ping(cfg) {
  try {
    const response = await fetch(`http://127.0.0.1:${cfg.port}/ping`, { cache: "no-store" });
    const data = await response.json();
    return !!(data.ok && data.app === "felldl");
  } catch {
    return false;
  }
}

chrome.downloads.onCreated.addListener(async (item) => {
  if (item.byExtensionId === chrome.runtime.id || item.state === "interrupted") return;

  const cfg = await getConfig();
  if (!shouldTakeOver(item.url, cfg)) return;

  if (!(await hasHostPermission(item.url))) {
    let host = "该网站";
    try { host = new URL(item.url).hostname; } catch {}
    if (!warnedUnauthorizedHosts.has(host)) {
      warnedUnauthorizedHosts.add(host);
      await notify("网站尚未授权", `${host} 的下载仍由浏览器处理。请打开 Felldl 扩展弹窗，授权该网站后再启用接管。`);
    }
    return;
  }

  if (!(await ping(cfg))) {
    await notify("Felldl 未运行", "已使用浏览器原生下载。启动 Felldl 后可自动接管。");
    return;
  }

  try {
    await sendToFelldl(item, cfg);
    // 加入 Felldl 成功且权限仍有效之后，才取消原生下载。
    if (!(await hasHostPermission(item.url))) return;
    await chrome.downloads.cancel(item.id).catch(() => {});
    await chrome.downloads.removeFile(item.id).catch(() => {});
    await chrome.downloads.erase({ id: item.id }).catch(() => {});
    await notify("已交给 Felldl", item.filename || shortUrl(item.url));
  } catch (error) {
    // 加入队列失败时不取消浏览器下载。
    await chrome.downloads.resume(item.id).catch(() => {});
    await notify("Felldl 接管失败", `${String(error.message || error)}；浏览器下载会继续。`);
  }
});

function shortUrl(url) {
  try {
    const parsed = new URL(url);
    return parsed.pathname.split("/").pop() || parsed.hostname;
  } catch {
    return url.slice(0, 60);
  }
}

async function notify(title, message) {
  try {
    await chrome.notifications.create({
      type: "basic",
      iconUrl: "icons/icon128.png",
      title,
      message: message.slice(0, 200),
    });
  } catch {
    // 通知被浏览器禁用时，不影响原生下载。
  }
}

function specificOptionalOrigins(origins) {
  return [...new Set((origins || []).filter((pattern) => {
    // 仅为精确的 http(s) 主机注册脚本，绝不把广泛授权模式变成全站注入。
    const match = /^(https?):\/\/([^/*]+)\/\*$/.exec(pattern);
    return !!match && !match[2].includes("*") && !/^(127\.0\.0\.1|localhost|\[::1\])$/i.test(match[2]);
  }))];
}

async function syncContentScriptPermissions() {
  try {
    const granted = await chrome.permissions.getAll();
    const matches = specificOptionalOrigins(granted.origins);
    const registered = await chrome.scripting.getRegisteredContentScripts({ ids: [CONTENT_SCRIPT_ID] });
    if (registered.length) {
      await chrome.scripting.unregisterContentScripts({ ids: [CONTENT_SCRIPT_ID] });
    }
    if (matches.length) {
      await chrome.scripting.registerContentScripts([{
        id: CONTENT_SCRIPT_ID,
        matches,
        js: ["content.js"],
        runAt: "document_idle",
        persistAcrossSessions: true,
      }]);
    }
  } catch (error) {
    console.warn("Felldl: 无法同步已授权站点的页面功能", error);
  }
}

chrome.permissions.onAdded.addListener(() => { syncContentScriptPermissions(); });
chrome.permissions.onRemoved.addListener(() => {
  warnedUnauthorizedHosts.clear();
  syncContentScriptPermissions();
});
chrome.runtime.onStartup.addListener(() => { syncContentScriptPermissions(); });

chrome.runtime.onInstalled.addListener(() => {
  chrome.contextMenus.removeAll(() => {
    chrome.contextMenus.create({
      id: "felldl-download-link",
      title: "使用 Felldl 下载此链接",
      contexts: ["link"],
    });
    chrome.contextMenus.create({
      id: "felldl-download-selection",
      title: "Felldl 批量下载选中的链接",
      contexts: ["selection"],
    });
  });
  syncContentScriptPermissions();
});

// 浏览器启动时对已授权的站点恢复动态注册。
syncContentScriptPermissions();

chrome.contextMenus.onClicked.addListener(async (info, tab) => {
  if (info.menuItemId === "felldl-download-link" && info.linkUrl) {
    const cfg = await getConfig();
    const count = await sendMany([info.linkUrl], cfg, tab);
    if (!count) await notify("Felldl 未添加下载", "站点未授权或 Felldl 未运行。请在扩展弹窗授权网站；浏览器原生下载不受影响。");
  }
  if (info.menuItemId === "felldl-download-selection" && tab?.id != null) {
    let urls = [];
    try {
      const response = await chrome.tabs.sendMessage(tab.id, { type: "getSelectionLinks" });
      urls = response?.urls || [];
    } catch {
      // 尚未为该页面授权时，内容脚本不会运行。
    }
    if (!urls.length && info.linkUrl) urls = [info.linkUrl];
    if (!urls.length) {
      await notify("Felldl", "尚未发现链接。先在扩展弹窗授权当前网站，再重新打开页面选择链接。");
      return;
    }
    const cfg = await getConfig();
    const count = await sendMany(urls, cfg, tab);
    if (!count) await notify("Felldl 未添加下载", "站点未授权或 Felldl 未运行。请在扩展弹窗授权网站；浏览器原生下载不受影响。");
  }
});

async function sendMany(urls, cfg, tab) {
  let ok = 0;
  let blocked = 0;
  for (const url of urls) {
    try {
      if (!(await hasHostPermission(url))) {
        blocked++;
        continue;
      }
      const cookie = await cookiesFor(url);
      const body = { url, referer: tab?.url || undefined, cookie: cookie || undefined };
      const response = await fetch(
        `http://127.0.0.1:${cfg.port}/add?token=${encodeURIComponent(cfg.token)}`,
        {
          method: "POST",
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify(body),
        }
      );
      const data = await response.json().catch(() => null);
      if (response.ok && data?.ok) ok++;
    } catch {
      // 单个失败继续处理其余链接。
    }
  }
  if (blocked) {
    await notify("部分网站未授权", `${blocked} 个链接未发送给 Felldl。请在扩展弹窗授权对应网站后重试。`);
  }
  const panel = await panelMode(cfg);
  if (ok > 0 && panel !== "none") await notify("Felldl", `已添加 ${ok} 个下载任务`);
  return ok;
}

async function panelMode(cfg) {
  try {
    const response = await fetch(
      `http://127.0.0.1:${cfg.port}/config?token=${encodeURIComponent(cfg.token)}`,
      { cache: "no-store" }
    );
    const data = await response.json();
    return data?.browser_panel || "notify";
  } catch {
    return "notify";
  }
}

chrome.runtime.onMessage.addListener((message, sender, sendResponse) => {
  if (message?.type === "sendLinks") {
    (async () => {
      const cfg = await getConfig();
      const count = await sendMany(message.urls || [], cfg, sender.tab);
      sendResponse({ ok: count > 0, count });
    })();
    return true;
  }
  if (message?.type === "pingFelldl") {
    (async () => {
      const cfg = await getConfig();
      sendResponse({ ok: await ping(cfg) });
    })();
    return true;
  }
});

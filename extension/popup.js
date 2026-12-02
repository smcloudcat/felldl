const $ = (id) => document.getElementById(id);
const DEFAULTS = {
  enabled: false,
  port: 8899,
  token: "",
  allowDomains: "",
  skipExts: "",
  minSize: 0,
};

const fields = {
  enabled: $("enabledSw"),
  port: $("port"),
  token: $("token"),
  allowDomains: $("allowDomains"),
  skipExts: $("skipExts"),
};
let currentTab = null;
let currentOrigin = null;
let currentHostname = null;

function toast(message) {
  const element = $("toast");
  element.textContent = message;
  element.classList.add("show");
  setTimeout(() => element.classList.remove("show"), 2200);
}

function hostPattern(url) {
  try {
    const parsed = new URL(url);
    if (!/^https?:$/.test(parsed.protocol)) return null;
    if (/^(127\.0\.0\.1|localhost|\[::1\])$/i.test(parsed.hostname)) return null;
    return `${parsed.protocol}//${parsed.hostname}/*`;
  } catch {
    return null;
  }
}

function parseDomains(value) {
  return String(value || "").split(",").map((domain) => domain.trim().toLowerCase()).filter(Boolean);
}

async function getCurrentTab() {
  try {
    const [tab] = await chrome.tabs.query({ active: true, currentWindow: true });
    currentTab = tab || null;
    const pattern = hostPattern(tab?.url || "");
    if (!pattern) {
      currentOrigin = null;
      currentHostname = null;
      $("siteStatus").textContent = "当前页面不支持站点授权（例如浏览器设置页、扩展商店或本地页面）。";
      ["grantSiteBtn", "addSiteBtn", "removeSiteBtn"].forEach((id) => { $(id).disabled = true; });
      return;
    }
    currentOrigin = pattern;
    currentHostname = new URL(tab.url).hostname.toLowerCase();
    await refreshSiteState();
  } catch {
    $("siteStatus").textContent = "无法读取当前标签页。请切换到普通网站页面后重新打开扩展。";
  }
}

async function refreshSiteState() {
  if (!currentOrigin || !currentHostname) return;
  try {
    const [granted, config] = await Promise.all([
      chrome.permissions.contains({ origins: [currentOrigin] }),
      chrome.storage.local.get(DEFAULTS),
    ]);
    const allowlisted = parseDomains(config.allowDomains).includes(currentHostname);
    const status = [
      `当前：${currentHostname}`,
      granted ? "站点权限已授权（Cookie 仅在授权站点读取）" : "尚未授权；下载仍由浏览器处理",
      allowlisted ? "已加入自动接管白名单" : "未加入自动接管白名单",
    ];
    $("siteStatus").textContent = status.join("；");
    $("grantSiteBtn").textContent = granted ? "已授权当前网站（点击可撤销）" : "授权当前网站";
    $("addSiteBtn").disabled = !granted || allowlisted;
    $("removeSiteBtn").disabled = !allowlisted;
    $("addSiteBtn").textContent = allowlisted ? "本站已在自动接管白名单" : "将本站加入自动接管白名单";
  } catch {
    $("siteStatus").textContent = `当前：${currentHostname}；无法读取授权状态。`;
  }
}

async function ping(port) {
  try {
    const response = await fetch(`http://127.0.0.1:${port}/ping`, { cache: "no-store" });
    const data = await response.json();
    return data.ok && data.app === "felldl" ? data : null;
  } catch {
    return null;
  }
}

async function refreshStatus(port) {
  const dot = $("statusDot");
  const text = $("statusText");
  const sub = $("statusSub");
  dot.className = "dot";
  text.textContent = "检测中…";
  sub.textContent = "";
  const data = await ping(port);
  if (data) {
    dot.classList.add("on");
    text.textContent = "Felldl 在线";
    sub.textContent = `v${data.version} · 127.0.0.1:${port}`;
  } else {
    dot.classList.add("off");
    text.textContent = "Felldl 未运行";
    sub.textContent = "启动桌面客户端后即可接管下载";
  }
}

async function load() {
  const config = await chrome.storage.local.get(DEFAULTS);
  fields.port.value = config.port;
  fields.token.value = config.token;
  fields.allowDomains.value = config.allowDomains;
  fields.skipExts.value = config.skipExts;
  fields.enabled.classList.toggle("on", !!config.enabled);
  fields.enabled.setAttribute("aria-checked", String(!!config.enabled));
  await Promise.all([getCurrentTab(), refreshStatus(config.port)]);
}

function toggleEnabled() {
  const enabled = !fields.enabled.classList.contains("on");
  fields.enabled.classList.toggle("on", enabled);
  fields.enabled.setAttribute("aria-checked", String(enabled));
}
fields.enabled.addEventListener("click", toggleEnabled);
fields.enabled.addEventListener("keydown", (event) => {
  if (event.key === "Enter" || event.key === " ") {
    event.preventDefault();
    toggleEnabled();
  }
});

$("grantSiteBtn").addEventListener("click", async () => {
  if (!currentOrigin) return;
  const button = $("grantSiteBtn");
  button.disabled = true;
  try {
    const granted = await chrome.permissions.contains({ origins: [currentOrigin] });
    if (granted) {
      const removed = await chrome.permissions.remove({ origins: [currentOrigin] });
      toast(removed ? "已撤销本站权限；浏览器下载保持原样" : "未能撤销本站权限");
    } else {
      // 权限请求由明确的按钮点击触发，按当前站点的协议与主机申请。
      const accepted = await chrome.permissions.request({ origins: [currentOrigin] });
      toast(accepted ? "本站已授权。是否自动接管请另行加入白名单。" : "未授权；浏览器下载仍会正常进行。");
    }
  } catch (error) {
    toast(`站点授权失败：${error.message || error}`);
  }
  await refreshSiteState();
  button.disabled = false;
});

$("addSiteBtn").addEventListener("click", async () => {
  if (!currentHostname) return;
  const granted = await chrome.permissions.contains({ origins: [currentOrigin] });
  if (!granted) {
    toast("请先授权本站，再加入自动接管白名单。");
    return;
  }
  const domains = parseDomains(fields.allowDomains.value);
  if (!domains.includes(currentHostname)) domains.push(currentHostname);
  fields.allowDomains.value = domains.join(", ");
  await save({ quiet: true });
  toast("本站已加入白名单；启用总开关后才会自动接管。");
  await refreshSiteState();
});

$("removeSiteBtn").addEventListener("click", async () => {
  if (!currentHostname) return;
  fields.allowDomains.value = parseDomains(fields.allowDomains.value)
    .filter((host) => host !== currentHostname)
    .join(", ");
  await save({ quiet: true });
  toast("本站已从自动接管白名单移除。");
  await refreshSiteState();
});

async function save({ quiet = false } = {}) {
  const config = {
    enabled: fields.enabled.classList.contains("on"),
    port: Math.max(1, Math.min(65535, Number(fields.port.value) || 8899)),
    token: fields.token.value.trim(),
    allowDomains: parseDomains(fields.allowDomains.value).join(", "),
    skipExts: fields.skipExts.value.trim(),
    minSize: 0,
  };
  fields.port.value = config.port;
  fields.allowDomains.value = config.allowDomains;
  await chrome.storage.local.set(config);
  if (!quiet) toast("已保存。仅已授权且在白名单中的站点会自动接管。");
  await Promise.all([refreshStatus(config.port), refreshSiteState()]);
}

$("saveBtn").addEventListener("click", () => save());
load();

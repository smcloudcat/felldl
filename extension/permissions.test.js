const assert = require("node:assert/strict");
const fs = require("node:fs");
const path = require("node:path");
const test = require("node:test");
const vm = require("node:vm");

const backgroundSource = fs.readFileSync(path.join(__dirname, "background.js"), "utf8");

function event() {
  const listeners = [];
  return {
    addListener(listener) { listeners.push(listener); },
    listeners,
  };
}

function makeHarness({ granted = false, config = {}, addOk = true } = {}) {
  const calls = {
    cancel: [], removeFile: [], erase: [], resume: [], cookies: [], notifications: [], fetch: [],
  };
  const events = {
    downloadCreated: event(), installed: event(), startup: event(),
    permissionsAdded: event(), permissionsRemoved: event(), contextClicked: event(), message: event(),
  };
  const chrome = {
    runtime: {
      id: "felldl-test",
      onInstalled: events.installed,
      onStartup: events.startup,
      onMessage: events.message,
    },
    storage: {
      local: {
        async get(defaults) { return { ...defaults, ...config }; },
      },
    },
    downloads: {
      onCreated: events.downloadCreated,
      async cancel(id) { calls.cancel.push(id); },
      async removeFile(id) { calls.removeFile.push(id); },
      async erase(query) { calls.erase.push(query); },
      async resume(id) { calls.resume.push(id); },
    },
    permissions: {
      onAdded: events.permissionsAdded,
      onRemoved: events.permissionsRemoved,
      async contains() { return granted; },
      async getAll() { return { origins: granted ? ["https://files.example.test/*"] : [] }; },
    },
    cookies: {
      async getAll(query) {
        calls.cookies.push(query);
        return [{ name: "session", value: "secret" }];
      },
    },
    notifications: {
      async create(value) { calls.notifications.push(value); },
    },
    contextMenus: {
      removeAll(callback) { callback?.(); },
      create() {},
      onClicked: events.contextClicked,
    },
    scripting: {
      async getRegisteredContentScripts() { return []; },
      async unregisterContentScripts() {},
      async registerContentScripts() {},
    },
  };
  const sandbox = {
    chrome,
    URL,
    console,
    encodeURIComponent,
    fetch: async (url, options = {}) => {
      calls.fetch.push({ url: String(url), options });
      if (String(url).endsWith("/ping")) {
        return { ok: true, async json() { return { ok: true, app: "felldl" }; } };
      }
      if (String(url).includes("/add?")) {
        return {
          ok: addOk,
          async json() { return addOk ? { ok: true, id: "task-1" } : { ok: false, error: "no" }; },
          async text() { return "failed"; },
        };
      }
      return { ok: true, async json() { return { browser_panel: "none" }; } };
    },
    setTimeout,
  };
  vm.runInNewContext(backgroundSource, sandbox, { filename: "background.js" });
  return { calls, events };
}

const item = {
  id: 27,
  url: "https://files.example.test/archive.zip",
  referrer: "https://files.example.test/",
  filename: "archive.zip",
  state: "in_progress",
};

test("ungranted site is not cancelled and does not expose cookies", async () => {
  const { calls, events } = makeHarness({
    granted: false,
    config: { enabled: true, allowDomains: "files.example.test" },
  });

  await events.downloadCreated.listeners[0](item);

  assert.deepEqual(calls.cancel, []);
  assert.deepEqual(calls.removeFile, []);
  assert.deepEqual(calls.erase, []);
  assert.deepEqual(calls.cookies, []);
  assert.equal(calls.fetch.some((call) => call.url.includes("/add?")), false);
  assert.match(calls.notifications.at(-1).message, /浏览器处理/);
});

test("whitelist defaults empty, so downloads stay native even after site grant", async () => {
  const { calls, events } = makeHarness({
    granted: true,
    config: { enabled: true, allowDomains: "" },
  });

  await events.downloadCreated.listeners[0](item);

  assert.deepEqual(calls.cancel, []);
  assert.deepEqual(calls.cookies, []);
  assert.equal(calls.fetch.length, 0);
});

test("authorized and allowlisted site is handed off, then native download is cancelled", async () => {
  const { calls, events } = makeHarness({
    granted: true,
    config: { enabled: true, allowDomains: "files.example.test" },
  });

  await events.downloadCreated.listeners[0](item);

  assert.equal(calls.cookies.length, 1);
  assert.equal(calls.cookies[0].url, item.url);
  assert.equal(calls.fetch.some((call) => call.url.includes("/add?")), true);
  assert.deepEqual(calls.cancel, [item.id]);
  assert.deepEqual(calls.removeFile, [item.id]);
  assert.equal(calls.erase.length, 1);
  assert.equal(calls.erase[0].id, item.id);
  assert.deepEqual(Object.keys(calls.erase[0]), ["id"]);
});

test("Felldl add failure does not cancel the browser download", async () => {
  const { calls, events } = makeHarness({
    granted: true,
    addOk: false,
    config: { enabled: true, allowDomains: "files.example.test" },
  });

  await events.downloadCreated.listeners[0](item);

  assert.deepEqual(calls.cancel, []);
  assert.deepEqual(calls.removeFile, []);
  assert.deepEqual(calls.resume, [item.id]);
  assert.match(calls.notifications.at(-1).message, /浏览器下载会继续/);
});

test("allowlist matches the host exactly, not an arbitrary subdomain", async () => {
  const { calls, events } = makeHarness({
    granted: true,
    config: { enabled: true, allowDomains: "example.test" },
  });

  await events.downloadCreated.listeners[0]({ ...item, url: "https://files.example.test/archive.zip" });

  assert.deepEqual(calls.cancel, []);
  assert.deepEqual(calls.cookies, []);
  assert.deepEqual(calls.fetch, []);
});

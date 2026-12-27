import test from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import vm from "node:vm";
import ts from "typescript";
import { webcrypto } from "node:crypto";
import { reactive, toRaw } from "vue";
import zhCN from "../src/i18n/zh-CN.js";
import enUS from "../src/i18n/en-US.js";
import {
  LOCALE_STORAGE_KEY,
  LOCALE_OPTIONS,
  detectLocale,
  locale,
  setLocale,
  toggleLocale,
  t,
  onLocaleChange,
  formatDateTime,
  formatUptimeDuration,
  translateBackendMessage,
} from "../src/i18n/index.js";

function flattenCatalog(obj, prefix = "", out = new Map()) {
  for (const [key, value] of Object.entries(obj)) {
    const fullKey = prefix ? `${prefix}.${key}` : key;
    if (value && typeof value === "object" && !Array.isArray(value)) {
      flattenCatalog(value, fullKey, out);
    } else {
      out.set(fullKey, value);
    }
  }
  return out;
}

function extractPlaceholders(str) {
  return [...String(str).matchAll(/\{([a-zA-Z0-9_]+)\}/g)]
    .map((m) => m[1])
    .sort();
}

function createCoreFixture() {
  const source = ["store", "core", "mcp", "tools"]
    .map((name) =>
      fs.readFileSync(
        new URL("../src/services/" + name + ".js", import.meta.url),
        "utf8",
      ),
    )
    .join("\n");
  const names = [...source.matchAll(/export \{([^}]+)\};/g)].flatMap((m) =>
    m[1]
      .split(",")
      .map((s) => s.trim())
      .filter(Boolean),
  );
  const listeners = [];
  const context = vm.createContext({
    reactive,
    toRaw,
    t,
    locale,
    onLocaleChange: (fn) => {
      const off = onLocaleChange(fn);
      listeners.push(off);
      return off;
    },
    formatDateTime,
    formatUptimeDuration,
    translateBackendMessage,
    crypto: webcrypto,
    structuredClone,
    TextEncoder,
    URL,
    URLSearchParams,
    Uint8Array,
    Uint32Array,
    DataView,
    Map,
    Set,
    Date,
    Blob,
    console,
    setTimeout() {},
    localStorage: {
      getItem() {
        return null;
      },
      setItem() {},
      removeItem() {},
    },
    document: {
      getElementById() {
        return null;
      },
      activeElement: null,
    },
    window: {
      location: {
        origin: "http://localhost",
        hostname: "localhost",
        host: "localhost",
      },
      matchMedia() {
        return { matches: false };
      },
    },
    router: { push() {}, replace() {} },
    navigator: { clipboard: { writeText: async () => {} } },
  });
  const syntax = ts.createSourceFile(
    "i18n-core-fixture.js",
    source,
    ts.ScriptTarget.Latest,
    true,
    ts.ScriptKind.JS,
  );
  const body = syntax.statements
    .filter(
      (node) => !ts.isImportDeclaration(node) && !ts.isExportDeclaration(node),
    )
    .map((node) => node.getText(syntax))
    .join("\n");
  vm.runInContext(
    body.replace(
      "export function configureNavigation",
      "function configureNavigation",
    ) + `\nglobalThis.actions={${names.join(",")}};`,
    context,
  );
  return {
    c: context.actions,
    cleanup() {
      for (const off of listeners) off();
    },
  };
}

test("zh-CN 与 en-US 词典键集合 100% 一致、无空值且占位符对齐", () => {
  const zhMap = flattenCatalog(zhCN);
  const enMap = flattenCatalog(enUS);

  const missingInEn = [...zhMap.keys()].filter((key) => !enMap.has(key));
  const missingInZh = [...enMap.keys()].filter((key) => !zhMap.has(key));
  assert.deepEqual(missingInEn, [], "en-US 缺少词条");
  assert.deepEqual(missingInZh, [], "zh-CN 缺少词条");
  assert.ok(zhMap.size > 200, "词典应覆盖全站词条");

  for (const [key, zhValue] of zhMap.entries()) {
    const enValue = enMap.get(key);
    assert.equal(typeof zhValue, "string", `zh-CN.${key} 必须为字符串`);
    assert.equal(typeof enValue, "string", `en-US.${key} 必须为字符串`);
    assert.ok(zhValue.trim().length > 0, `zh-CN.${key} 不能为空`);
    assert.ok(enValue.trim().length > 0, `en-US.${key} 不能为空`);
    assert.equal(
      /[\u4e00-\u9fff]/.test(enValue),
      false,
      `en-US.${key} 存在未翻译中文：${enValue}`,
    );
    assert.deepEqual(
      extractPlaceholders(enValue),
      extractPlaceholders(zhValue),
      `占位符不一致：${key}`,
    );
  }
});

test("语言自动检测遵循 localStorage 优先、zh* 回退 zh-CN、其余默认 en-US", () => {
  const makeStorage = (val) => ({
    getItem(k) {
      return k === LOCALE_STORAGE_KEY ? val : null;
    },
  });

  assert.equal(
    detectLocale(makeStorage("zh-CN"), { language: "en-US" }),
    "zh-CN",
  );
  assert.equal(
    detectLocale(makeStorage("en-US"), { language: "zh-CN" }),
    "en-US",
  );
  assert.equal(detectLocale(makeStorage(null), { language: "zh-CN" }), "zh-CN");
  assert.equal(detectLocale(makeStorage(null), { language: "zh-TW" }), "zh-CN");
  assert.equal(
    detectLocale(makeStorage(null), { language: "zh-Hans" }),
    "zh-CN",
  );
  assert.equal(detectLocale(makeStorage(null), { language: "zh" }), "zh-CN");
  assert.equal(detectLocale(makeStorage(null), { language: "en-US" }), "en-US");
  assert.equal(detectLocale(makeStorage(null), { language: "en-GB" }), "en-US");
  assert.equal(detectLocale(makeStorage(null), { language: "ja-JP" }), "en-US");
  assert.equal(detectLocale(makeStorage(null), { language: "fr-FR" }), "en-US");
  assert.equal(detectLocale(makeStorage(null), { language: "" }), "en-US");
  assert.equal(detectLocale(null, null), "en-US");
});

test("setLocale 与 toggleLocale 同步更新响应式 locale、document.lang、document.title 与持久化存储", () => {
  const store = new Map();
  const prevStorage = globalThis.localStorage;
  const prevDoc = globalThis.document;
  globalThis.localStorage = {
    getItem: (k) => store.get(k) ?? null,
    setItem: (k, v) => store.set(k, String(v)),
  };
  globalThis.document = {
    documentElement: { lang: "" },
    title: "",
  };
  try {
    setLocale("en-US");
    assert.equal(locale.value, "en-US");
    assert.equal(store.get(LOCALE_STORAGE_KEY), "en-US");
    assert.equal(globalThis.document.documentElement.lang, "en-US");
    assert.equal(globalThis.document.title, "RemoteOps Relay Admin");

    toggleLocale();
    assert.equal(locale.value, "zh-CN");
    assert.equal(store.get(LOCALE_STORAGE_KEY), "zh-CN");
    assert.equal(globalThis.document.documentElement.lang, "zh-CN");
    assert.equal(globalThis.document.title, "RemoteOps Relay 管理控制台");

    assert.equal(LOCALE_OPTIONS.length, 2);
    assert.deepEqual(
      LOCALE_OPTIONS.map((o) => o.code),
      ["zh-CN", "en-US"],
    );
  } finally {
    globalThis.localStorage = prevStorage;
    globalThis.document = prevDoc;
  }
});

test("参数插值、运行时长格式化与后端中文错误映射在双语下表现正确", () => {
  setLocale("zh-CN", { persist: false });
  assert.equal(t("agents.shutdownSelected", { count: 5 }), "关闭所选（5）");
  assert.equal(formatUptimeDuration(90061), "1天 1小时 1分");
  assert.equal(formatUptimeDuration(3661), "1小时 1分 1秒");
  assert.equal(formatUptimeDuration(65), "1分 5秒");
  assert.equal(translateBackendMessage("用户名或密码错误"), "用户名或密码错误");

  setLocale("en-US", { persist: false });
  assert.equal(
    t("agents.shutdownSelected", { count: 5 }),
    "Shutdown Selected (5)",
  );
  assert.equal(formatUptimeDuration(90061), "1d 1h 1m");
  assert.equal(formatUptimeDuration(3661), "1h 1m 1s");
  assert.equal(formatUptimeDuration(65), "1m 5s");
  assert.equal(
    translateBackendMessage("用户名或密码错误"),
    "Invalid username or password",
  );
  assert.equal(
    translateBackendMessage("Agent 拒绝关闭：Agent 不在线"),
    "Agent refused shutdown: Agent is offline",
  );
  assert.match(
    translateBackendMessage(
      "global_guide_conflict：指引已更新，请重新读取并合并",
    ),
    /global_guide_conflict/,
  );
});

test("en-US 模式下核心表头、权限标签、工具分区与空状态均输出英文并响应切换", () => {
  const { c, cleanup } = createCoreFixture();
  try {
    setLocale("en-US", { persist: false });
    const controllerCol = c.sessionColumnDefinitions.find(
      (col) => col.key === "controller",
    );
    assert.equal(controllerCol?.label, "Controller");
    assert.equal(c.permissionLabel("full_access"), "Full Access");
    assert.equal(c.mcpControlModeLabel("step_by_step"), "Step-by-Step");
    assert.equal(c.TOOL_SECTIONS[0][1], "Global Settings");
    assert.equal(c.TOOL_SYNC_LABELS.apply_failed, "Apply Failed");

    c.clearSessionFilters();
    c.applyApiData(
      {
        version: "0.2.0",
        uptime_seconds: 90061,
        online_agents: 0,
        active_sessions: 0,
        connected_controllers: 1,
        pending_approvals: 0,
        in_flight_requests: 0,
      },
      {},
      [
        {
          agent_instance_id: "agent-1",
          hostname: "HOST-1",
          state: "online",
          permission_mode: "read_only",
          mcp_control_mode: "read_only",
        },
      ],
      [],
      [],
    );
    assert.equal(c.relayInfo.uptime, "1d 1h 1m");
    assert.equal(c.agents[0].permissionLabel, "Read-Only");
    assert.equal(
      c.sessionEmptyState(true).title,
      "Controller connected, awaiting device pairing",
    );
    c.state.filters.keyword = "missing";
    assert.equal(c.sessionEmptyState(true).title, "No matching sessions");

    // 实时切换回 zh-CN，已加载数据应立即同步更新
    setLocale("zh-CN", { persist: false });
    assert.equal(controllerCol?.label, "控制端");
    assert.equal(c.relayInfo.uptime, "1天 1小时 1分");
    assert.equal(c.agents[0].permissionLabel, "只读");
    assert.equal(c.TOOL_SECTIONS[0][1], "全局设置");
    assert.equal(c.sessionEmptyState(true).title, "暂无匹配会话");
  } finally {
    cleanup();
  }
});

test("源码零非注释硬编码中文残留且无私网示例 IP", () => {
  const srcRoot = new URL("../src", import.meta.url);
  const zhFile = path.resolve(
    new URL("../src/i18n/zh-CN.js", import.meta.url).pathname.replace(
      /^\/([A-Za-z]:)/,
      "$1",
    ),
  );
  const files = [];
  function walk(dir) {
    for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
      const full = path.join(dir, entry.name);
      if (entry.isDirectory()) walk(full);
      else if (/\.(vue|js|ts|css)$/.test(entry.name)) files.push(full);
    }
  }
  walk(srcRoot.pathname.replace(/^\/([A-Za-z]:)/, "$1"));

  const chineseViolations = [];
  const privateIpViolations = [];

  const privateIpRe = new RegExp(["192", "168", "\\d+", "\\d+"].join("\\."));
  for (const file of files) {
    const content = fs.readFileSync(file, "utf8");
    if (privateIpRe.test(content)) {
      privateIpViolations.push(path.relative(process.cwd(), file));
    }
    if (path.resolve(file) === zhFile) continue;

    // 剥离块注释、HTML 注释和单行 // 注释（保留 URL 中的 //）
    const stripped = content
      .replace(/\/\*[\s\S]*?\*\//g, "")
      .replace(/<!--[\s\S]*?-->/g, "")
      .replace(/(^|[^:])\/\/.*$/gm, "$1");

    if (/[\u4e00-\u9fff]/.test(stripped)) {
      const sample = stripped
        .split(/\r?\n/)
        .filter((line) => /[\u4e00-\u9fff]/.test(line))
        .slice(0, 3)
        .map((line) => line.trim());
      chineseViolations.push({ file, sample });
    }
  }

  assert.deepEqual(
    chineseViolations,
    [],
    `发现非注释硬编码中文：${JSON.stringify(chineseViolations, null, 2)}`,
  );
  assert.deepEqual(
    privateIpViolations,
    [],
    `发现残留内网示例 IP：${privateIpViolations.join(", ")}`,
  );
});

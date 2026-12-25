import { ref } from "vue";
import zhCN from "./zh-CN.js";
import enUS from "./en-US.js";

export const LOCALE_STORAGE_KEY = "remoteops_relay_admin_locale";
export const SUPPORTED_LOCALES = ["zh-CN", "en-US"];

export const messages = {
  "zh-CN": zhCN,
  "en-US": enUS,
};

export const LOCALE_OPTIONS = [
  {
    code: "zh-CN",
    label: zhCN.locale.shortName,
    nativeName: zhCN.locale.nativeName,
  },
  {
    code: "en-US",
    label: enUS.locale.shortName,
    nativeName: enUS.locale.nativeName,
  },
];

export function normalizeLocale(raw) {
  if (!raw || typeof raw !== "string") return null;
  const trimmed = raw.trim();
  if (trimmed === "zh-CN" || /^zh(?:[-_]|$)/i.test(trimmed)) return "zh-CN";
  if (trimmed === "en-US" || /^en(?:[-_]|$)/i.test(trimmed)) return "en-US";
  return null;
}

export function detectLocale(storageOverride, navigatorOverride) {
  const storage =
    storageOverride !== undefined
      ? storageOverride
      : typeof localStorage !== "undefined"
        ? localStorage
        : null;
  if (storage && typeof storage.getItem === "function") {
    try {
      const saved = storage.getItem(LOCALE_STORAGE_KEY);
      if (SUPPORTED_LOCALES.includes(saved)) return saved;
    } catch (_) {}
  }

  const nav =
    navigatorOverride !== undefined
      ? navigatorOverride
      : typeof navigator !== "undefined"
        ? navigator
        : null;
  const lang =
    nav?.language || (Array.isArray(nav?.languages) ? nav.languages[0] : "");
  if (typeof lang === "string" && /^zh(?:[-_]|$)/i.test(lang.trim())) {
    return "zh-CN";
  }
  return "en-US";
}

export const locale = ref(detectLocale());

const localeListeners = new Set();

export function onLocaleChange(listener) {
  localeListeners.add(listener);
  return () => localeListeners.delete(listener);
}

function lookupMessage(catalog, key) {
  const parts = String(key).split(".");
  let current = catalog;
  for (const part of parts) {
    if (
      current == null ||
      typeof current !== "object" ||
      !Object.hasOwn(current, part)
    ) {
      return undefined;
    }
    current = current[part];
  }
  return typeof current === "string" ? current : undefined;
}

export function t(key, params) {
  const currentLocale = locale.value;
  const template =
    lookupMessage(messages[currentLocale], key) ??
    lookupMessage(messages["en-US"], key) ??
    lookupMessage(messages["zh-CN"], key) ??
    String(key);
  if (!params || typeof params !== "object") return template;
  return template.replace(/\{([a-zA-Z0-9_]+)\}/g, (match, name) =>
    Object.hasOwn(params, name) && params[name] !== undefined
      ? String(params[name])
      : match,
  );
}

export function applyDocumentLocale(next = locale.value) {
  if (typeof document === "undefined") return;
  if (document.documentElement) {
    document.documentElement.lang = next;
  }
  document.title = t("app.documentTitle");
}

export function setLocale(next, options = {}) {
  if (!SUPPORTED_LOCALES.includes(next)) return locale.value;
  const persist = options.persist !== false;
  locale.value = next;
  if (persist && typeof localStorage !== "undefined") {
    try {
      localStorage.setItem(LOCALE_STORAGE_KEY, next);
    } catch (_) {}
  }
  applyDocumentLocale(next);
  for (const listener of localeListeners) {
    try {
      listener(next);
    } catch (_) {}
  }
  return next;
}

export function toggleLocale() {
  return setLocale(locale.value === "zh-CN" ? "en-US" : "zh-CN");
}

export function formatDateTime(value) {
  if (!value) return "-";
  const date = new Date(value);
  return Number.isNaN(date.getTime())
    ? String(value)
    : date.toLocaleString(locale.value, { hour12: false });
}

export function formatUptimeDuration(seconds) {
  if (seconds === undefined || seconds === null || Number.isNaN(seconds))
    return "-";
  const sec = Number(seconds);
  const d = Math.floor(sec / 86400);
  const h = Math.floor((sec % 86400) / 3600);
  const m = Math.floor((sec % 3600) / 60);
  const s = sec % 60;
  if (d > 0) return t("time.uptimeDays", { d, h, m });
  if (h > 0) return t("time.uptimeHours", { h, m, s });
  return t("time.uptimeMinutes", { m, s });
}

const backendExactMap = new Map(
  Object.keys(zhCN.backendErrors).map((key) => [
    zhCN.backendErrors[key],
    enUS.backendErrors[key],
  ]),
);

const backendPrefixPairs = Object.keys(zhCN.backendErrorPrefixes).map((key) => [
  zhCN.backendErrorPrefixes[key],
  enUS.backendErrorPrefixes[key],
]);

export function translateBackendMessage(message) {
  if (message === undefined || message === null) return "";
  const text = String(message);
  if (locale.value === "zh-CN" || !text) return text;
  const trimmed = text.trim();
  const exact = backendExactMap.get(trimmed);
  if (exact) return exact;
  for (const [zhPrefix, enPrefix] of backendPrefixPairs) {
    if (trimmed.startsWith(zhPrefix)) {
      const remainder = trimmed.slice(zhPrefix.length);
      if (!remainder) return enPrefix;
      const mappedRemainder = backendExactMap.get(remainder.trim());
      return mappedRemainder
        ? `${enPrefix}${mappedRemainder}`
        : `${enPrefix}${remainder}`;
    }
  }
  return text;
}

export function useI18n() {
  return {
    locale,
    t,
    setLocale,
    toggleLocale,
    applyDocumentLocale,
    formatDateTime,
    formatUptimeDuration,
    translateBackendMessage,
    LOCALE_OPTIONS,
  };
}

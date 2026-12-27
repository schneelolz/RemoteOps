import type { Ref } from "vue";

export type Locale = "zh-CN" | "en-US";

export interface LocaleOption {
  code: Locale;
  label: string;
  nativeName: string;
}

export declare const LOCALE_STORAGE_KEY: string;
export declare const SUPPORTED_LOCALES: readonly Locale[];
export declare const LOCALE_OPTIONS: readonly LocaleOption[];
export declare const messages: Record<Locale, Record<string, unknown>>;
export declare const locale: Ref<Locale>;

export declare function normalizeLocale(raw: unknown): Locale | null;
export declare function detectLocale(
  storageOverride?: Pick<Storage, "getItem"> | null,
  navigatorOverride?: {
    language?: string;
    languages?: readonly string[];
  } | null,
): Locale;
export declare function onLocaleChange(
  listener: (next: Locale) => void,
): () => boolean;
export declare function t(
  key: string,
  params?: Record<string, string | number | boolean | null | undefined>,
): string;
export declare function applyDocumentLocale(next?: Locale): void;
export declare function setLocale(
  next: Locale,
  options?: { persist?: boolean },
): Locale;
export declare function toggleLocale(): Locale;
export declare function formatDateTime(value: unknown): string;
export declare function formatUptimeDuration(seconds: unknown): string;
export declare function translateBackendMessage(message: unknown): string;
export declare function useI18n(): {
  locale: Ref<Locale>;
  t: typeof t;
  setLocale: typeof setLocale;
  toggleLocale: typeof toggleLocale;
  applyDocumentLocale: typeof applyDocumentLocale;
  formatDateTime: typeof formatDateTime;
  formatUptimeDuration: typeof formatUptimeDuration;
  translateBackendMessage: typeof translateBackendMessage;
  LOCALE_OPTIONS: readonly LocaleOption[];
};

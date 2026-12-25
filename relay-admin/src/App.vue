<script setup lang="ts">
import {
  computed,
  nextTick,
  onMounted,
  onBeforeUnmount,
  watch,
  ref,
} from "vue";
import { useRoute, RouterLink, RouterView } from "vue-router";
import { router } from "./router";
import { version as frontendVersion } from "../package.json";
import {
  LayoutDashboard,
  Radio,
  Monitor,
  Plug,
  MonitorCheck,
  Boxes,
  FileText,
  Tag,
  Network,
  KeyRound,
  ShieldCheck,
  ScrollText,
  RefreshCw,
  LogOut,
  Server,
} from "@lucide/vue";
import * as c from "./services/operations";
import {
  LOCALE_OPTIONS,
  applyDocumentLocale,
  locale,
  setLocale,
  t,
} from "./i18n";
import LoginView from "./views/LoginView.vue";
import ActionDialogs from "./components/ActionDialogs.vue";
import DetailDrawer from "./components/DetailDrawer.vue";
import RemoteOpsMark from "./components/RemoteOpsMark.vue";

const route = useRoute(),
  ready = ref(false);

const menuKeys = [
  "overview",
  "sessions",
  "agents",
  "mcp",
  "human",
  "tools",
  "global-guide",
  "release-catalog",
  "tcp-forward",
  "identity",
  "settings",
  "audit",
] as const;

const menus = computed(() =>
  menuKeys.map((key) => [key, t(`app.menus.${key}`)] as const),
);

const sectionHeaders = computed<Record<number, string>>(() => ({
  0: t("app.sections.monitoring"),
  3: t("app.sections.capabilities"),
  9: t("app.sections.security"),
}));

const icons = [
  LayoutDashboard,
  Radio,
  Monitor,
  Plug,
  MonitorCheck,
  Boxes,
  FileText,
  Tag,
  Network,
  KeyRound,
  ShieldCheck,
  ScrollText,
];

function leave() {
  c.invalidateMcpView(true);
  c.invalidateToolsView();
}
function systemTheme() {
  if (c.state.theme === "system") c.applyTheme();
}
function returnToPage(event: PageTransitionEvent) {
  if (event.persisted) void c.refreshCurrent();
}
watch(
  () => route.fullPath,
  async () => {
    await c.activatePage(
      String(route.name || "overview"),
      String(route.params.section || "settings"),
    );
    await nextTick();
    document.querySelector<HTMLElement>("main h1")?.focus();
  },
);
router.beforeEach((to, from) => {
  if (to.fullPath === from.fullPath) return true;
  if (c.state.toolCenter.busy || c.state.shutdownBusy) {
    c.showToast(t("app.busySwitchToast"), "info");
    return false;
  }
  if (
    (c.state.toolCenter.guideDraft !== null ||
      (c.state.toolCenter.draft && c.state.activeModal === "toolCenterEdit") ||
      c.state.unsavedViews.size > 0) &&
    !confirm(t("app.unsavedLeaveConfirm"))
  )
    return false;
  c.state.unsavedViews.clear();
  return true;
});
onMounted(async () => {
  applyDocumentLocale();
  c.applyTheme();
  c.restoreVisibleColumns();
  await c.restoreSession();
  ready.value = true;
  await c.activatePage(
    String(route.name || "overview"),
    String(route.params.section || "settings"),
  );
  window.addEventListener("pagehide", leave);
  window.addEventListener("pageshow", returnToPage);
  window
    .matchMedia("(prefers-color-scheme: dark)")
    .addEventListener("change", systemTheme);
});
onBeforeUnmount(() => {
  window.removeEventListener("pagehide", leave);
  window.removeEventListener("pageshow", returnToPage);
  window
    .matchMedia("(prefers-color-scheme: dark)")
    .removeEventListener("change", systemTheme);
});
</script>
<template>
  <div v-if="!ready" class="app-boot" role="status">
    <div class="brand-badge brand-badge-lg brand-badge-mark" aria-hidden="true">
      <RemoteOpsMark :size="56" />
    </div>
    <p class="app-boot-text">{{ t("app.bootConnecting") }}</p>
  </div>
  <LoginView v-else-if="!c.state.isLoggedIn" />
  <template v-else>
    <aside class="sidebar">
      <header class="sidebar-header">
        <div class="brand-badge brand-badge-mark" aria-hidden="true">
          <RemoteOpsMark :size="36" />
        </div>
        <div class="brand-lockup">
          <div class="brand-title">
            Remote<span class="brand-title-accent">Ops</span>
          </div>
          <div class="brand-sub">{{ t("app.brandSub") }}</div>
        </div>
      </header>
      <nav class="sidebar-nav" :aria-label="t('app.navAriaLabel')">
        <template v-for="(menu, i) in menus" :key="menu[0]">
          <div v-if="sectionHeaders[i]" class="nav-section-title">
            {{ sectionHeaders[i] }}
          </div>
          <RouterLink
            class="nav-item"
            :class="{ active: route.name === menu[0] }"
            :to="menu[0] === 'tools' ? '/tools/settings' : '/' + menu[0]"
          >
            <component :is="icons[i]" :size="18" aria-hidden="true" />
            <span class="nav-label">{{ menu[1] }}</span>
            <span
              v-if="menu[0] === 'agents' && c.agents.length"
              class="nav-badge"
              >{{ c.agents.length }}</span
            >
            <span
              v-else-if="menu[0] === 'sessions' && c.relayInfo.activeSessions"
              class="nav-badge"
              >{{ c.relayInfo.activeSessions }}</span
            >
          </RouterLink>
          <div
            v-if="menu[0] === 'tools' && route.name === 'tools'"
            class="tools-subnav"
          >
            <RouterLink
              v-for="section in c.TOOL_SECTIONS"
              :key="section[0]"
              class="nav-item"
              :class="{ active: route.params.section === section[0] }"
              :to="'/tools/' + section[0]"
              >{{ section[1] }}</RouterLink
            >
          </div>
        </template>
      </nav>
      <footer class="sidebar-footer">
        <div class="sidebar-footer-row">
          <span
            class="badge"
            :class="c.state.api.connected ? 'badge-online' : 'badge-danger'"
          >
            <span class="badge-dot" aria-hidden="true"></span>
            {{
              c.state.api.connected
                ? t("app.statusOnline")
                : t("app.statusError")
            }}
          </span>
        </div>
        <p class="sidebar-version">
          {{
            t("app.versionLine", {
              backend: c.relayInfo.version,
              frontend: frontendVersion,
            })
          }}
        </p>
      </footer>
    </aside>
    <div class="main-wrapper">
      <header class="topbar">
        <div class="topbar-left">
          <div class="relay-meta">
            <div class="relay-icon-chip" aria-hidden="true">
              <Server :size="16" />
            </div>
            <div class="relay-name-box">
              <strong class="relay-name">{{ c.relayInfo.address }}</strong>
              <span
                v-if="
                  c.relayInfo.host &&
                  c.relayInfo.host !== '-' &&
                  c.relayInfo.host !== c.relayInfo.address
                "
                class="relay-addr font-mono"
                >{{ c.relayInfo.host }}</span
              >
            </div>
          </div>
        </div>
        <div class="topbar-actions">
          <button
            class="btn btn-secondary btn-sm"
            :disabled="c.state.api.loading"
            @click="c.refreshCurrent()"
          >
            <RefreshCw
              :size="15"
              :class="{ 'icon-spin': c.state.api.loading }"
              aria-hidden="true"
            />
            <span>{{
              c.state.api.loading ? t("app.refreshing") : t("app.refresh")
            }}</span>
          </button>
          <div
            class="locale-switch"
            role="group"
            :aria-label="t('locale.switchAriaLabel')"
          >
            <button
              v-for="opt in LOCALE_OPTIONS"
              :key="opt.code"
              type="button"
              class="locale-switch-btn"
              :class="{ active: locale === opt.code }"
              :aria-pressed="locale === opt.code"
              :lang="opt.code"
              @click="setLocale(opt.code)"
            >
              {{ opt.label }}
            </button>
          </div>
          <select
            class="select theme-select"
            :aria-label="t('app.themeAriaLabel')"
            :value="c.state.theme"
            @change="c.setTheme(($event.target as HTMLSelectElement).value)"
          >
            <option value="system">{{ t("app.themeSystem") }}</option>
            <option value="light">{{ t("app.themeLight") }}</option>
            <option value="dark">{{ t("app.themeDark") }}</option>
          </select>
          <div
            class="admin-pill"
            :title="t('app.currentAdminTitle', { user: c.state.adminUser })"
          >
            <span class="avatar" aria-hidden="true">{{
              (c.state.adminUser || "A").slice(0, 1).toUpperCase()
            }}</span>
            <span class="admin-pill-name">{{ c.state.adminUser }}</span>
          </div>
          <button
            class="btn btn-ghost btn-sm"
            :title="t('app.logoutTitle')"
            @click="c.logout()"
          >
            <LogOut :size="15" aria-hidden="true" />
            <span>{{ t("app.logout") }}</span>
          </button>
        </div>
      </header>
      <main class="content-area" id="main-content">
        <div
          v-if="c.state.api.error"
          class="mcp-error content-banner"
          role="alert"
        >
          <span>{{ t("app.apiReadErrorBanner") }}</span>
        </div>
        <RouterView />
      </main>
    </div>
    <ActionDialogs /><DetailDrawer />
  </template>
  <div
    id="toast-container"
    class="toast-container"
    role="status"
    aria-live="polite"
  >
    <div
      v-for="toast in c.toasts"
      :key="toast.id"
      class="toast show"
      :class="'toast-' + toast.type"
    >
      {{ toast.message }}
    </div>
  </div>
</template>

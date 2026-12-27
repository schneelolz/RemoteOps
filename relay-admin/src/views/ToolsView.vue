<script setup lang="ts">
import { computed, nextTick, watch } from "vue";
import { useRoute } from "vue-router";
import { Plus, Upload } from "@lucide/vue";
import * as c from "../services/operations";
import { t } from "../i18n";
import type { Catalog, ManagedTool, SyncStatus } from "../models";
import EmptyState from "../components/EmptyState.vue";
import ToolInsightsPanel from "../components/ToolInsightsPanel.vue";

const route = useRoute(),
  tc = c.state.toolCenter;
const section = computed(() => String(route.params.section || "settings"));
const catalog = computed(() => tc.snapshot as Catalog | null);
const disabled = computed(() => tc.busy || tc.loading || !catalog.value);
const tools = computed(() =>
  (catalog.value?.tools || []).filter(
    (item) =>
      (!tc.keyword ||
        `${item.name} ${item.id} ${item.purpose}`
          .toLowerCase()
          .includes(tc.keyword.toLowerCase())) &&
      (tc.filter === "all" ||
        (tc.filter === "enabled" ? item.enabled : !item.enabled)),
  ),
);
const toolPages = computed(() =>
  Math.max(1, Math.ceil(tools.value.length / tc.listPageSize)),
);
const toolPage = computed(() =>
  Math.min(toolPages.value, Math.max(1, tc.listPage)),
);
const visibleTools = computed(() =>
  tools.value.slice(
    (toolPage.value - 1) * tc.listPageSize,
    toolPage.value * tc.listPageSize,
  ),
);
watch(
  () => [tc.keyword, tc.filter, tc.listPageSize],
  () => {
    tc.listPage = 1;
  },
);
watch(
  () => [tc.nodeKeyword, tc.nodeFilter],
  async () => {
    await nextTick();
    document.querySelector(".tools-sync-scroll")?.scrollTo({ top: 0 });
  },
);
function changeToolPage(delta: number) {
  tc.listPage = Math.max(1, Math.min(toolPages.value, toolPage.value + delta));
}
const labels = computed<Record<SyncStatus, string>>(() => ({
  synced: t("tools.sync.status.synced"),
  pending: t("tools.sync.status.pending"),
  update_pending: t("tools.sync.status.update_pending"),
  apply_failed: t("tools.sync.status.apply_failed"),
  offline: t("tools.sync.status.offline"),
  upgrade_required: t("tools.sync.status.upgrade_required"),
}));
const notes = computed<Record<SyncStatus, string>>(() => ({
  synced: t("tools.sync.notes.synced"),
  pending: t("tools.sync.notes.pending"),
  update_pending: t("tools.sync.notes.update_pending"),
  apply_failed: t("tools.sync.notes.apply_failed"),
  offline: t("tools.sync.notes.offline"),
  upgrade_required: t("tools.sync.notes.upgrade_required"),
}));
const nodes = computed(() =>
  (catalog.value?.nodes || []).map((n) => ({
    ...n,
    sync_status: c.toolNodeStatus(n, catalog.value?.revision) as SyncStatus,
  })),
);
const counts = computed(() =>
  Object.fromEntries(
    Object.keys(labels.value).map((key) => [
      key,
      nodes.value.filter((n) => n.sync_status === key).length,
    ]),
  ),
);
const filtered = computed(() =>
  nodes.value.filter(
    (n) =>
      (tc.nodeFilter === "all" || n.sync_status === tc.nodeFilter) &&
      (!tc.nodeKeyword ||
        `${n.hostname} ${n.agent_instance_id}`
          .toLowerCase()
          .includes(tc.nodeKeyword.toLowerCase())),
  ),
);
const pages = computed(() =>
  Math.max(1, Math.ceil(filtered.value.length / 25)),
);
const page = computed(() => Math.max(1, Math.min(tc.nodePage, pages.value)));
const rows = computed(() =>
  filtered.value.slice((page.value - 1) * 25, page.value * 25),
);
function changePage(delta: number) {
  tc.nodePage = Math.max(1, Math.min(pages.value, page.value + delta));
  document.querySelector(".tools-sync-scroll")?.scrollTo({ top: 0 });
}
function packages(item: ManagedTool) {
  return item.versions.flatMap((v) => v.packages);
}
function platformStatusKey(
  item: ManagedTool,
): "passed" | "failed" | "untested" {
  const p = packages(item);
  if (
    p.some((pkg) =>
      pkg.tests.some(
        (x) =>
          x.status === "passed" && (!pkg.tool.requires_desktop || x.desktop),
      ),
    )
  ) {
    return "passed";
  }
  if (p.some((pkg) => pkg.tests.some((x) => x.status === "failed"))) {
    return "failed";
  }
  return "untested";
}
function platformStatus(item: ManagedTool) {
  const key = platformStatusKey(item);
  if (key === "passed") return t("tools.list.testPassed");
  if (key === "failed") return t("tools.list.testFailed");
  return t("tools.list.testUntested");
}
function platformBadgeClass(item: ManagedTool) {
  const key = platformStatusKey(item);
  return key === "passed"
    ? "badge-online"
    : key === "failed"
      ? "badge-danger"
      : "badge-offline";
}
</script>
<template>
  <div
    class="content-container tool-center"
    :class="{
      'tools-sync-page': section === 'sync',
      'table-page-viewport': section === 'list',
    }"
  >
    <nav class="tools-mobile-nav" :aria-label="t('tools.mobileNavAriaLabel')">
      <RouterLink
        v-for="s in c.TOOL_SECTIONS"
        :key="s[0]"
        :to="'/tools/' + s[0]"
        class="btn btn-sm"
        :class="section === s[0] ? 'btn-primary' : 'btn-secondary'"
        >{{ s[1] }}</RouterLink
      >
    </nav>
    <header class="page-header">
      <div>
        <h1 class="page-title" tabindex="-1">
          {{
            section === "settings"
              ? t("tools.sections.settings")
              : section === "sync"
                ? t("tools.sections.sync")
                : section === "insights"
                  ? t("tools.sections.insights")
                  : t("tools.sections.list")
          }}
        </h1>
        <p class="page-desc">
          {{
            section === "settings"
              ? t("tools.descriptions.settings")
              : section === "sync"
                ? t("tools.descriptions.sync")
                : section === "insights"
                  ? t("tools.descriptions.insights")
                  : t("tools.descriptions.list")
          }}
        </p>
      </div>
      <div class="action-row">
        <button
          v-if="section === 'list'"
          class="btn btn-primary btn-sm"
          :disabled="disabled"
          @click="c.openToolCenterEditor()"
        >
          <Plus :size="15" aria-hidden="true" />
          <span>{{ t("tools.settings.addToolBtn") }}</span>
        </button>
      </div>
    </header>
    <p v-if="tc.error" class="mcp-error" role="alert">{{ tc.error }}</p>

    <template v-if="section === 'settings'">
      <section class="card compact-policy-bar">
        <div class="compact-policy-main">
          <h2 class="compact-policy-title">
            {{ t("tools.settings.policyTitle") }}
          </h2>
          <span
            class="badge"
            :class="catalog?.enabled ? 'badge-online' : 'badge-offline'"
          >
            <span class="badge-dot" aria-hidden="true"></span>
            {{
              catalog?.enabled
                ? t("tools.settings.policyOn")
                : t("tools.settings.policyOff")
            }}
          </span>
          <span class="tag">{{
            t("tools.settings.revisionTag", {
              revision: catalog?.revision ?? "—",
            })
          }}</span>
          <span class="compact-policy-hint">
            {{
              catalog?.enabled
                ? t("tools.settings.policyOnHint")
                : t("tools.settings.policyOffHint")
            }}
          </span>
        </div>
        <label class="tool-permission permission-pill">
          <input
            type="checkbox"
            role="switch"
            :aria-label="t('tools.settings.switchAriaLabel')"
            :checked="catalog?.enabled"
            :disabled="disabled"
            @change="
              c.toolCenterMutation(
                {
                  action: 'set_policy',
                  enabled: ($event.target as HTMLInputElement).checked,
                },
                t('tools.settings.policyUpdatedToast'),
              )
            "
          />
          <span>{{
            catalog?.enabled
              ? t("tools.settings.policyOn")
              : t("tools.settings.policyOff")
          }}</span>
        </label>
      </section>

      <section class="card tools-guide">
        <div class="tools-guide-heading">
          <h2 class="section-title">{{ t("tools.settings.guideTitle") }}</h2>
          <button
            v-if="tc.guideDraft === null"
            id="tool-guide-edit"
            class="btn btn-secondary btn-sm"
            :disabled="disabled"
            @click="c.editToolGuide()"
          >
            {{ t("tools.settings.editGuideBtn") }}
          </button>
        </div>
        <pre v-if="tc.guideDraft === null" class="tools-guide-text">{{
          catalog?.guide_markdown || t("tools.settings.guideEmpty")
        }}</pre>
        <form v-else @submit="c.saveToolGuide">
          <label class="input-label" for="tool-guide-input">{{
            t("tools.settings.guideLabel")
          }}</label>
          <textarea
            id="tool-guide-input"
            v-model="tc.guideDraft"
            class="input font-mono tools-guide-input"
            rows="14"
            :disabled="tc.busy"
          />
          <p
            v-if="tc.guideError"
            id="tool-guide-error"
            class="mcp-error"
            role="alert"
            tabindex="-1"
          >
            {{ tc.guideError }}
          </p>
          <div class="tools-guide-actions">
            <button
              id="tool-guide-template"
              type="button"
              class="btn btn-secondary"
              :disabled="tc.busy || !!tc.guideDraft"
              @click="c.useToolGuideTemplate()"
            >
              {{ t("tools.settings.fillTemplateBtn") }}
            </button>
            <button
              type="button"
              class="btn btn-secondary"
              :disabled="tc.busy"
              @click="c.cancelToolGuide()"
            >
              {{ t("common.cancel") }}
            </button>
            <button type="submit" class="btn btn-primary" :disabled="tc.busy">
              {{
                tc.busy ? t("common.saving") : t("tools.settings.saveGuideBtn")
              }}
            </button>
          </div>
        </form>
      </section>
    </template>

    <template v-else-if="section === 'insights'">
      <ToolInsightsPanel />
    </template>

    <template v-else-if="section === 'sync'">
      <section class="tools-sync-section">
        <div
          class="tools-sync-summary"
          role="group"
          :aria-label="t('tools.sync.filterAriaLabel')"
        >
          <button
            v-for="(label, key) in labels"
            :key="key"
            type="button"
            class="sync-stat-chip"
            :class="{ active: tc.nodeFilter === key }"
            @click="
              c.filterToolNodes(
                tc.nodeFilter === key ? 'all' : key,
                'nodeFilter',
              )
            "
          >
            <span class="sync-stat-label">{{ label }}</span>
            <strong class="font-mono">{{ counts[key] }}</strong>
          </button>
        </div>

        <div class="filter-toolbar tools-toolbar compact-toolbar">
          <div class="input-group toolbar-search">
            <label for="tools-node-search" class="sr-only">{{
              t("tools.sync.searchLabel")
            }}</label>
            <input
              id="tools-node-search"
              class="input"
              type="search"
              :value="tc.nodeKeyword"
              :placeholder="t('tools.sync.searchPlaceholder')"
              @input="
                c.filterToolNodes(
                  ($event.target as HTMLInputElement).value,
                  'nodeKeyword',
                )
              "
            />
          </div>
          <div class="input-group toolbar-select">
            <label for="tools-node-filter" class="sr-only">{{
              t("tools.sync.statusSelectLabel")
            }}</label>
            <select
              id="tools-node-filter"
              class="select"
              :value="tc.nodeFilter"
              @change="
                c.filterToolNodes(
                  ($event.target as HTMLSelectElement).value,
                  'nodeFilter',
                )
              "
            >
              <option value="all">{{ t("common.allStatuses") }}</option>
              <option v-for="(label, key) in labels" :key="key" :value="key">
                {{ label }}
              </option>
            </select>
          </div>
        </div>

        <div class="table-container tools-sync-container">
          <div class="table-header-bar">
            <span class="table-helper-text">
              {{
                t("tools.sync.catalogRevisionLine", {
                  revision: catalog?.revision ?? t("common.notLoaded"),
                })
              }}
            </span>
          </div>
          <div
            class="table-wrapper tools-sync-scroll"
            role="region"
            :aria-label="t('tools.sync.listRegionAriaLabel')"
            tabindex="0"
          >
            <table class="ops-table tools-sync-table">
              <thead>
                <tr>
                  <th>{{ t("tools.sync.colNode") }}</th>
                  <th>{{ t("tools.sync.colStatus") }}</th>
                  <th>{{ t("tools.sync.colAppliedRevision") }}</th>
                  <th>{{ t("tools.sync.colNote") }}</th>
                </tr>
              </thead>
              <tbody>
                <tr v-for="n in rows" :key="n.agent_instance_id">
                  <td>
                    <strong class="table-primary-text">{{
                      n.hostname || n.agent_instance_id
                    }}</strong>
                  </td>
                  <td>
                    <span
                      class="badge"
                      :class="
                        n.sync_status === 'synced'
                          ? 'badge-online'
                          : n.sync_status === 'apply_failed'
                            ? 'badge-danger'
                            : n.sync_status === 'offline'
                              ? 'badge-offline'
                              : 'badge-info'
                      "
                    >
                      <span class="badge-dot" aria-hidden="true"></span>
                      {{ labels[n.sync_status] }}
                    </span>
                  </td>
                  <td
                    class="font-mono"
                    :data-label="t('tools.sync.appliedRevisionLabel')"
                  >
                    {{ n.applied_revision ?? t("tools.sync.unconfirmed") }}
                  </td>
                  <td>{{ notes[n.sync_status] }}</td>
                </tr>
                <tr v-if="!rows.length">
                  <td colspan="4">
                    {{
                      tc.loading
                        ? t("tools.sync.loadingText")
                        : t("tools.sync.emptyText")
                    }}
                  </td>
                </tr>
              </tbody>
            </table>
          </div>
          <footer class="tools-pagination">
            <span role="status">{{
              t("tools.sync.paginationStatus", {
                total: filtered.length,
                page,
                pages,
              })
            }}</span>
            <div>
              <button
                class="btn btn-secondary btn-sm"
                :disabled="page <= 1"
                @click="changePage(-1)"
              >
                {{ t("common.prevPage") }}
              </button>
              <button
                class="btn btn-secondary btn-sm"
                :disabled="page >= pages"
                @click="changePage(1)"
              >
                {{ t("common.nextPage") }}
              </button>
            </div>
          </footer>
        </div>
      </section>
    </template>

    <template v-else>
      <div class="filter-toolbar tools-toolbar compact-toolbar">
        <div class="input-group toolbar-search">
          <label for="tools-search" class="sr-only">{{
            t("tools.list.searchLabel")
          }}</label>
          <input
            id="tools-search"
            v-model="tc.keyword"
            class="input"
            type="search"
            :placeholder="t('tools.list.searchPlaceholder')"
          />
        </div>
        <div class="input-group toolbar-select">
          <label for="tools-filter" class="sr-only">{{
            t("tools.list.filterLabel")
          }}</label>
          <select id="tools-filter" v-model="tc.filter" class="select">
            <option value="all">{{ t("tools.list.filterAll") }}</option>
            <option value="enabled">{{ t("common.status.enabled") }}</option>
            <option value="disabled">{{ t("common.status.disabled") }}</option>
          </select>
        </div>
        <button
          class="btn btn-secondary btn-sm"
          :disabled="disabled"
          @click="c.openToolPackageImport()"
        >
          <Upload :size="14" aria-hidden="true" />
          <span>{{ t("tools.list.uploadImportBtn") }}</span>
        </button>
      </div>

      <section class="table-container">
        <div v-if="tools.length" class="table-wrapper">
          <table class="ops-table tools-table">
            <thead>
              <tr>
                <th>{{ t("tools.list.colToolPurpose") }}</th>
                <th>{{ t("tools.list.colVersionsPlatforms") }}</th>
                <th>{{ t("tools.list.colVerification") }}</th>
                <th>{{ t("tools.list.colPlatformTests") }}</th>
                <th>{{ t("tools.list.colEnabledStatus") }}</th>
                <th>{{ t("common.actions") }}</th>
              </tr>
            </thead>
            <tbody>
              <tr v-for="item in visibleTools" :key="item.id">
                <td>
                  <strong class="table-primary-text">{{ item.name }}</strong>
                  <div class="table-secondary-text font-mono">
                    {{ item.id }}
                  </div>
                  <p class="tools-purpose">{{ item.purpose }}</p>
                </td>
                <td>
                  <div class="table-primary-text">
                    {{
                      t("tools.list.versionsPackagesCount", {
                        versions: item.versions.length,
                        packages: packages(item).length,
                      })
                    }}
                  </div>
                  <div class="table-secondary-text">
                    {{
                      [
                        ...new Set(
                          packages(item).flatMap((p) =>
                            p.tool.platforms.map((x) => x.os + " / " + x.arch),
                          ),
                        ),
                      ].join(", ")
                    }}
                  </div>
                </td>
                <td :data-label="t('tools.list.colVerification')">
                  <span
                    class="badge"
                    :class="
                      packages(item).length &&
                      packages(item).every((p) => p.file_verified)
                        ? 'badge-online'
                        : 'badge-info'
                    "
                  >
                    {{
                      packages(item).length &&
                      packages(item).every((p) => p.file_verified)
                        ? t("tools.list.verified")
                        : t("tools.list.pendingVerify")
                    }}
                  </span>
                </td>
                <td :data-label="t('tools.list.colPlatformTests')">
                  <span class="badge" :class="platformBadgeClass(item)">{{
                    platformStatus(item)
                  }}</span>
                </td>
                <td>
                  <label class="tool-permission">
                    <input
                      type="checkbox"
                      role="switch"
                      :aria-label="
                        t('tools.list.enableAriaLabel', { name: item.name })
                      "
                      :checked="item.enabled"
                      :disabled="disabled"
                      @change="
                        c.toolCenterMutation(
                          {
                            action: 'set_tool_enabled',
                            tool_id: item.id,
                            enabled: ($event.target as HTMLInputElement)
                              .checked,
                          },
                          t('tools.list.enabledUpdatedToast'),
                        )
                      "
                    />
                    <span>{{
                      item.enabled
                        ? t("common.status.enabled")
                        : t("common.status.disabled")
                    }}</span>
                  </label>
                </td>
                <td>
                  <div class="action-row">
                    <button
                      class="btn btn-secondary btn-sm"
                      @click="c.selectManagedTool(item.id)"
                    >
                      {{ t("common.details") }}
                    </button>
                    <button
                      class="btn btn-secondary btn-sm"
                      :disabled="disabled"
                      @click="c.openToolCenterEditor(item.id)"
                    >
                      {{ t("common.edit") }}
                    </button>
                  </div>
                </td>
              </tr>
            </tbody>
          </table>
        </div>
        <EmptyState
          v-else
          :title="
            tc.loading
              ? t('tools.list.emptyLoadingTitle')
              : t('tools.list.emptyNoneTitle')
          "
          :description="t('tools.list.emptyDesc')"
        />
        <footer
          v-if="tools.length"
          class="tools-pagination tools-list-pagination"
        >
          <span role="status">{{
            t("tools.list.paginationStatus", {
              total: tools.length,
              page: toolPage,
              pages: toolPages,
            })
          }}</span>
          <div>
            <label class="page-size-label">
              <span>{{ t("common.perPage") }}</span>
              <select
                v-model.number="tc.listPageSize"
                class="select"
                :aria-label="t('tools.list.pageSizeAriaLabel')"
              >
                <option :value="20">
                  {{ t("tools.list.pageSizeUnit", { n: 20 }) }}
                </option>
                <option :value="50">
                  {{ t("tools.list.pageSizeUnit", { n: 50 }) }}
                </option>
                <option :value="100">
                  {{ t("tools.list.pageSizeUnit", { n: 100 }) }}
                </option>
              </select>
            </label>
            <button
              class="btn btn-secondary btn-sm"
              :disabled="toolPage <= 1"
              @click="changeToolPage(-1)"
            >
              {{ t("common.prevPage") }}
            </button>
            <button
              class="btn btn-secondary btn-sm"
              :disabled="toolPage >= toolPages"
              @click="changeToolPage(1)"
            >
              {{ t("common.nextPage") }}
            </button>
          </div>
        </footer>
      </section>

      <details v-if="catalog?.audit?.length" class="card tools-audit">
        <summary>
          {{
            t("tools.list.recentAuditSummary", {
              count: catalog.audit.slice(0, 20).length,
            })
          }}
        </summary>
        <ul>
          <li v-for="(a, i) in catalog.audit.slice(0, 20)" :key="i">
            <span class="font-mono">{{ c.formatApiDate(a.created_at) }}</span> ·
            <strong>{{ a.actor }}</strong> · {{ a.action }} · {{ a.result }} ({{
              t("tools.list.auditRevision", { revision: a.revision })
            }})
          </li>
        </ul>
      </details>
    </template>
  </div>
</template>

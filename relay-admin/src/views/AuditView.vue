<script setup lang="ts">
import { computed, ref, watch } from "vue";
import { Download } from "@lucide/vue";
import * as c from "../services/operations";
import { t } from "../i18n";
import EmptyState from "../components/EmptyState.vue";

const page = ref(1);
const pageSize = ref(25);

const rows = computed(() =>
  c.auditLogs.filter(
    (a) =>
      (!c.state.filters.keyword ||
        [a.operator, a.target, a.details, a.action].some((v) =>
          String(v)
            .toLowerCase()
            .includes(c.state.filters.keyword.toLowerCase()),
        )) &&
      (c.state.filters.auditType === "ALL" ||
        a.action === c.state.filters.auditType) &&
      (c.state.filters.auditResult === "ALL" ||
        a.result === c.state.filters.auditResult),
  ),
);
const actions = computed(() => [...new Set(c.auditLogs.map((a) => a.action))]);
const hasFilters = computed(
  () =>
    Boolean(c.state.filters.keyword) ||
    c.state.filters.auditType !== "ALL" ||
    c.state.filters.auditResult !== "ALL",
);

const totalPages = computed(() =>
  Math.max(1, Math.ceil(rows.value.length / pageSize.value)),
);
const currentPage = computed(() =>
  Math.min(totalPages.value, Math.max(1, page.value)),
);
const pagedRows = computed(() =>
  rows.value.slice(
    (currentPage.value - 1) * pageSize.value,
    currentPage.value * pageSize.value,
  ),
);

watch(
  () => [
    c.state.filters.keyword,
    c.state.filters.auditType,
    c.state.filters.auditResult,
    pageSize.value,
  ],
  () => {
    page.value = 1;
  },
);

function clearFilters() {
  c.state.filters.keyword = "";
  c.state.filters.auditType = "ALL";
  c.state.filters.auditResult = "ALL";
}

function exportRows() {
  const quote = (value: unknown) =>
    '"' + String(value ?? "").replace(/"/g, '""') + '"';
  const csv = [
    [
      t("audit.csvHeaders.time"),
      t("audit.csvHeaders.operator"),
      t("audit.csvHeaders.action"),
      t("audit.csvHeaders.target"),
      t("audit.csvHeaders.result"),
      t("audit.csvHeaders.source"),
      t("audit.csvHeaders.details"),
    ],
    ...rows.value.map((a) => [
      a.time,
      a.operator,
      a.action,
      a.target,
      a.result,
      a.ip,
      a.details,
    ]),
  ]
    .map((row) =>
      row
        .map((v) => quote(/^[=+@\-\t\r]/.test(String(v)) ? "'" + v : v))
        .join(","),
    )
    .join("\r\n");
  const url = URL.createObjectURL(
    new Blob(["\uFEFF" + csv], { type: "text/csv;charset=utf-8" }),
  );
  const a = document.createElement("a");
  a.href = url;
  a.download = "remoteops-audit.csv";
  a.click();
  URL.revokeObjectURL(url);
}
</script>
<template>
  <div class="content-container table-page-viewport">
    <header class="page-header">
      <div>
        <h1 class="page-title" tabindex="-1">{{ t("audit.title") }}</h1>
        <p class="page-desc">{{ t("audit.desc") }}</p>
      </div>
      <div class="page-header-actions">
        <button
          class="btn btn-secondary btn-sm"
          :disabled="!rows.length"
          @click="exportRows"
        >
          <Download :size="15" aria-hidden="true" />
          <span>{{ t("audit.exportCsvBtn") }}</span>
        </button>
      </div>
    </header>

    <div class="filter-toolbar tools-toolbar compact-toolbar">
      <div class="input-group toolbar-search">
        <label for="audit-search" class="sr-only">{{
          t("audit.searchLabel")
        }}</label>
        <input
          id="audit-search"
          v-model="c.state.filters.keyword"
          class="input"
          type="search"
          :placeholder="t('audit.searchPlaceholder')"
        />
      </div>
      <div class="input-group toolbar-select">
        <label for="audit-type-filter" class="sr-only">{{
          t("audit.actionFilterLabel")
        }}</label>
        <select
          id="audit-type-filter"
          v-model="c.state.filters.auditType"
          class="select"
        >
          <option value="ALL">{{ t("audit.allActions") }}</option>
          <option v-for="action in actions" :key="action">{{ action }}</option>
        </select>
      </div>
      <div class="input-group toolbar-select">
        <label for="audit-result-filter" class="sr-only">{{
          t("audit.resultFilterLabel")
        }}</label>
        <select
          id="audit-result-filter"
          v-model="c.state.filters.auditResult"
          class="select"
        >
          <option value="ALL">{{ t("audit.allResults") }}</option>
          <option value="SUCCESS">{{ t("common.status.success") }}</option>
          <option value="FAILED">{{ t("common.status.failed") }}</option>
        </select>
      </div>
      <button
        v-if="hasFilters"
        type="button"
        class="btn btn-ghost btn-sm"
        @click="clearFilters"
      >
        {{ t("common.reset") }}
      </button>
    </div>

    <section class="table-container">
      <div v-if="pagedRows.length" class="table-wrapper">
        <table class="ops-table audit-table">
          <thead>
            <tr>
              <th>{{ t("audit.colTime") }}</th>
              <th>{{ t("audit.colOperatorSource") }}</th>
              <th>{{ t("audit.colAction") }}</th>
              <th>{{ t("audit.colTarget") }}</th>
              <th>{{ t("audit.colResult") }}</th>
              <th>{{ t("audit.colDetails") }}</th>
            </tr>
          </thead>
          <tbody>
            <tr v-for="(a, i) in pagedRows" :key="i">
              <td class="font-mono">{{ a.time }}</td>
              <td>
                <div class="table-primary-text">{{ a.operator }}</div>
                <div class="table-secondary-text font-mono">{{ a.ip }}</div>
              </td>
              <td>
                <span class="tag">{{ a.action }}</span>
              </td>
              <td class="font-mono">{{ a.target }}</td>
              <td>
                <span
                  class="badge"
                  :class="
                    a.result === 'SUCCESS' ? 'badge-online' : 'badge-danger'
                  "
                >
                  <span class="badge-dot" aria-hidden="true"></span>
                  {{
                    a.result === "SUCCESS"
                      ? t("common.status.success")
                      : t("common.status.failed")
                  }}
                </span>
              </td>
              <td>{{ a.details }}</td>
            </tr>
          </tbody>
        </table>
      </div>
      <EmptyState
        v-else
        :title="t('audit.emptyTitle')"
        :description="t('audit.emptyDesc')"
      />
      <footer v-if="rows.length" class="table-pagination">
        <span role="status">
          {{
            t("audit.paginationStatus", {
              total: rows.length,
              page: currentPage,
              pages: totalPages,
            })
          }}
        </span>
        <div class="table-pagination-controls">
          <label class="page-size-label">
            <span>{{ t("common.perPage") }}</span>
            <select
              v-model.number="pageSize"
              class="select"
              :aria-label="t('audit.pageSizeAriaLabel')"
            >
              <option :value="25">
                {{ t("audit.pageSizeUnit", { n: 25 }) }}
              </option>
              <option :value="50">
                {{ t("audit.pageSizeUnit", { n: 50 }) }}
              </option>
              <option :value="100">
                {{ t("audit.pageSizeUnit", { n: 100 }) }}
              </option>
            </select>
          </label>
          <button
            type="button"
            class="btn btn-secondary btn-sm"
            :disabled="currentPage <= 1"
            @click="page = Math.max(1, currentPage - 1)"
          >
            {{ t("common.prevPage") }}
          </button>
          <button
            type="button"
            class="btn btn-secondary btn-sm"
            :disabled="currentPage >= totalPages"
            @click="page = Math.min(totalPages, currentPage + 1)"
          >
            {{ t("common.nextPage") }}
          </button>
        </div>
      </footer>
    </section>
  </div>
</template>

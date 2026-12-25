<script setup lang="ts">
import { computed, ref, watch } from "vue";
import * as c from "../services/operations";
import { t } from "../i18n";
import ColumnPicker from "../components/ColumnPicker.vue";
import SessionsTable from "../components/SessionsTable.vue";

const page = ref(1);
const pageSize = ref(25);

const rows = computed(() => c.filteredSessions());
const empty = computed(() => c.sessionEmptyState(true));
const showWaitingNotice = computed(
  () =>
    rows.value.length > 0 &&
    !c.hasActiveSessionFilters() &&
    c.isControllerWaitingForPairing(),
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
    c.state.filters.status,
    c.state.filters.controllerType,
    c.state.filters.permissionMode,
    pageSize.value,
  ],
  () => {
    page.value = 1;
  },
);
</script>
<template>
  <div class="content-container table-page-viewport">
    <header class="page-header">
      <div>
        <h1 class="page-title" tabindex="-1">{{ t("sessions.title") }}</h1>
        <p class="page-desc">{{ t("sessions.desc") }}</p>
      </div>
      <div class="page-header-actions">
        <span v-if="showWaitingNotice" class="badge badge-info">
          <span class="badge-dot" aria-hidden="true"></span>
          {{ t("sessions.waitingBadge") }}
        </span>
        <button
          class="btn btn-secondary btn-sm"
          @click="c.openModal('purgeClosedSessions')"
        >
          {{ t("sessions.purgeClosedBtn") }}
        </button>
      </div>
    </header>

    <div class="filter-toolbar tools-toolbar compact-toolbar">
      <div class="input-group toolbar-search">
        <label class="sr-only" for="session-search">{{
          t("sessions.searchLabel")
        }}</label>
        <input
          id="session-search"
          v-model="c.state.filters.keyword"
          class="input"
          type="search"
          :placeholder="t('sessions.searchPlaceholder')"
        />
      </div>
      <div class="input-group toolbar-select">
        <label class="sr-only" for="session-status-filter">{{
          t("sessions.statusLabel")
        }}</label>
        <select
          id="session-status-filter"
          v-model="c.state.filters.status"
          class="select"
        >
          <option value="ALL">{{ t("common.allStatuses") }}</option>
          <option value="ACTIVE">{{ t("common.status.active") }}</option>
          <option value="WAITING">{{ t("common.status.waiting") }}</option>
          <option value="DEGRADED">{{ t("common.status.degraded") }}</option>
          <option value="CLOSED">{{ t("common.status.closed") }}</option>
        </select>
      </div>
      <div class="input-group toolbar-select">
        <label class="sr-only" for="session-controller-filter">{{
          t("sessions.controllerLabel")
        }}</label>
        <select
          id="session-controller-filter"
          v-model="c.state.filters.controllerType"
          class="select"
        >
          <option value="ALL">{{ t("sessions.allControllers") }}</option>
          <option value="AI (MCP)">{{ t("sessions.controllerAi") }}</option>
          <option value="Human">{{ t("sessions.controllerHuman") }}</option>
          <option value="None">{{ t("sessions.controllerNone") }}</option>
        </select>
      </div>
      <div class="input-group toolbar-select">
        <label class="sr-only" for="session-permission-filter">{{
          t("sessions.permissionLabel")
        }}</label>
        <select
          id="session-permission-filter"
          v-model="c.state.filters.permissionMode"
          class="select"
        >
          <option value="ALL">{{ t("sessions.allPermissions") }}</option>
          <option value="read_only">
            {{ t("sessions.permissionReadOnly") }}
          </option>
          <option value="approval_required">
            {{ t("sessions.permissionApproval") }}
          </option>
          <option value="full_access">
            {{ t("sessions.permissionFull") }}
          </option>
        </select>
      </div>
      <button
        v-if="c.hasActiveSessionFilters()"
        type="button"
        class="btn btn-ghost btn-sm"
        @click="c.clearSessionFilters()"
      >
        {{ t("common.reset") }}
      </button>
      <ColumnPicker
        scope="sessions"
        :definitions="c.sessionColumnDefinitions"
      />
    </div>

    <section class="table-container">
      <SessionsTable
        :rows="pagedRows"
        :empty-title="empty.title"
        :empty-description="empty.description"
        :show-clear-filters="empty.showClearFilters"
        @clear-filters="c.clearSessionFilters()"
      />
      <footer v-if="rows.length" class="table-pagination">
        <span role="status">
          {{
            t("sessions.paginationStatus", {
              matched: rows.length,
              total: c.sessions.length,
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
              :aria-label="t('sessions.pageSizeAriaLabel')"
            >
              <option :value="25">
                {{ t("sessions.pageSizeUnit", { n: 25 }) }}
              </option>
              <option :value="50">
                {{ t("sessions.pageSizeUnit", { n: 50 }) }}
              </option>
              <option :value="100">
                {{ t("sessions.pageSizeUnit", { n: 100 }) }}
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

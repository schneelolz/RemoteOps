<script setup lang="ts">
import { computed, ref, watch } from "vue";
import * as c from "../services/operations";
import { t } from "../i18n";
import ColumnPicker from "../components/ColumnPicker.vue";
import EmptyState from "../components/EmptyState.vue";

const page = ref(1);
const pageSize = ref(50);

const rows = computed(() => c.filteredAgents());
const eligible = computed(() => rows.value.filter(c.canShutdownAgent));
const allChecked = computed(
  () =>
    eligible.value.length > 0 &&
    eligible.value.every((a) => c.state.selectedAgents.has(a.id)),
);
const onlineCount = computed(
  () => c.agents.filter((a) => a.status === "online").length,
);
const offlineCount = computed(() => c.agents.length - onlineCount.value);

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
  () => [c.state.agentKeyword, c.state.agentStatus, pageSize.value],
  () => {
    page.value = 1;
  },
);

type Agent = (typeof c.agents)[number];

function isCodeActive(a: Agent) {
  return a.codeConfigured && c.isLeaseActive(a.leaseExpiresAt);
}

function statusLabel(status: string) {
  if (status === "online") return t("common.status.online");
  if (status === "reconnecting") return t("common.status.reconnecting");
  return t("common.status.offline");
}

function statusBadgeClass(status: string) {
  if (status === "online") return "badge-online";
  if (status === "reconnecting") return "badge-degraded";
  return "badge-offline";
}

function value(a: Agent, key: string) {
  const values: Record<string, unknown> = {
    connectionStatus: statusLabel(a.status),
    hostname: a.hostname,
    macAddress: a.macAddress,
    controlCode: isCodeActive(a)
      ? t("agents.codeActive")
      : t("agents.codeInactive"),
    session: a.sessionId,
    controlMode: t("sessions.controlModeDisplay", {
      permission: a.permissionLabel,
      mcp: a.mcpControlLabel,
    }),
    ready: a.ready ? t("common.status.ready") : t("common.status.notReady"),
    agentId: a.id,
    os: a.os,
    lease: a.lease,
    lastHeartbeat: a.heartbeat,
    paired: a.everPaired
      ? t("common.status.paired")
      : t("common.status.unpaired"),
  };
  return values[key] ?? "-";
}

function isMonoKey(key: string) {
  return ["macAddress", "session", "agentId"].includes(key);
}
</script>
<template>
  <div class="content-container table-page-viewport">
    <header class="page-header">
      <div>
        <h1 class="page-title" tabindex="-1">{{ t("agents.title") }}</h1>
        <p class="page-desc">{{ t("agents.desc") }}</p>
      </div>
      <div class="page-header-actions">
        <button
          class="btn btn-secondary btn-sm"
          :disabled="!c.state.selectedAgents.size || c.state.shutdownBusy"
          @click="c.openAgentShutdown(false)"
        >
          {{
            t("agents.shutdownSelected", {
              count: c.state.selectedAgents.size,
            })
          }}
        </button>
        <button
          class="btn btn-danger btn-sm"
          :disabled="!c.agents.some(c.canShutdownAgent) || c.state.shutdownBusy"
          @click="c.openAgentShutdown(true)"
        >
          {{ t("agents.shutdownAllOnline") }}
        </button>
      </div>
    </header>

    <div class="filter-toolbar tools-toolbar compact-toolbar">
      <div
        class="status-pills"
        role="group"
        :aria-label="t('agents.statusFilterAriaLabel')"
      >
        <button
          type="button"
          class="status-pill-btn"
          :class="{ active: c.state.agentStatus === 'ALL' }"
          @click="c.state.agentStatus = 'ALL'"
        >
          <span>{{ t("agents.filterAll") }}</span>
          <strong>{{ c.agents.length }}</strong>
        </button>
        <button
          type="button"
          class="status-pill-btn"
          :class="{ active: c.state.agentStatus === 'online' }"
          @click="c.state.agentStatus = 'online'"
        >
          <span>{{ t("common.status.online") }}</span>
          <strong>{{ onlineCount }}</strong>
        </button>
        <button
          type="button"
          class="status-pill-btn"
          :class="{ active: c.state.agentStatus === 'offline' }"
          @click="c.state.agentStatus = 'offline'"
        >
          <span>{{ t("common.status.offline") }}</span>
          <strong>{{ offlineCount }}</strong>
        </button>
      </div>

      <div class="input-group toolbar-search">
        <label class="sr-only" for="agent-search">{{
          t("agents.searchLabel")
        }}</label>
        <input
          id="agent-search"
          v-model="c.state.agentKeyword"
          class="input"
          type="search"
          :placeholder="t('agents.searchPlaceholder')"
        />
      </div>

      <button
        v-if="c.state.agentKeyword || c.state.agentStatus !== 'ALL'"
        type="button"
        class="btn btn-ghost btn-sm"
        @click="
          c.state.agentKeyword = '';
          c.state.agentStatus = 'ALL';
        "
      >
        {{ t("common.reset") }}
      </button>

      <ColumnPicker scope="agents" :definitions="c.agentColumnDefinitions" />
    </div>

    <section class="table-container">
      <div v-if="pagedRows.length" class="table-wrapper">
        <table class="ops-table">
          <thead>
            <tr>
              <th class="agent-selection-cell">
                <input
                  :aria-label="t('agents.selectVisibleAriaLabel')"
                  type="checkbox"
                  :checked="allChecked"
                  :disabled="!eligible.length"
                  @change="
                    c.selectVisibleAgents(
                      ($event.target as HTMLInputElement).checked,
                    )
                  "
                />
              </th>
              <th v-for="key in c.state.visibleColumns.agents" :key="key">
                {{
                  c.agentColumnDefinitions.find((col) => col.key === key)?.label
                }}
              </th>
              <th>{{ t("common.actions") }}</th>
            </tr>
          </thead>
          <tbody>
            <tr
              v-for="a in pagedRows"
              :key="a.id"
              :class="{ 'selected-row': c.state.selectedAgents.has(a.id) }"
              @click="c.openAgentDrawer(a.id)"
            >
              <td class="agent-selection-cell" @click.stop>
                <input
                  type="checkbox"
                  :aria-label="
                    t('agents.selectAgentAriaLabel', { hostname: a.hostname })
                  "
                  :checked="c.state.selectedAgents.has(a.id)"
                  :disabled="!c.canShutdownAgent(a) || c.state.shutdownBusy"
                  @change="
                    c.selectAgent(
                      a.id,
                      ($event.target as HTMLInputElement).checked,
                    )
                  "
                />
              </td>
              <td v-for="key in c.state.visibleColumns.agents" :key="key">
                <span
                  v-if="key === 'connectionStatus'"
                  class="badge"
                  :class="statusBadgeClass(a.status)"
                >
                  <span class="badge-dot" aria-hidden="true"></span>
                  {{ statusLabel(a.status) }}
                </span>
                <strong
                  v-else-if="key === 'hostname'"
                  class="table-primary-text"
                >
                  {{ a.hostname }}
                </strong>
                <span
                  v-else-if="key === 'controlCode'"
                  class="badge"
                  :class="isCodeActive(a) ? 'badge-info' : 'badge-offline'"
                >
                  {{ value(a, key) }}
                </span>
                <span
                  v-else-if="key === 'ready'"
                  class="ready-status"
                  :class="a.ready ? 'ready-status-yes' : 'ready-status-no'"
                >
                  <span class="ready-status-dot" aria-hidden="true"></span>
                  {{ value(a, key) }}
                </span>
                <span
                  v-else-if="key === 'controlMode'"
                  class="control-mode"
                  :class="
                    a.permissionMode === 'full_access'
                      ? 'control-mode-full'
                      : 'control-mode-readonly'
                  "
                >
                  <span class="control-mode-dot" aria-hidden="true"></span>
                  {{ value(a, key) }}
                </span>
                <span
                  v-else
                  :class="{
                    'font-mono': isMonoKey(key),
                    'agent-mono-cell': key === 'session' || key === 'agentId',
                  }"
                  :title="
                    key === 'session' || key === 'agentId'
                      ? String(value(a, key))
                      : undefined
                  "
                >
                  {{ value(a, key) }}
                </span>
              </td>
              <td @click.stop>
                <div class="action-row">
                  <button
                    class="btn btn-secondary btn-sm"
                    @click="c.openAgentDrawer(a.id)"
                  >
                    {{ t("common.details") }}
                  </button>
                  <button
                    class="btn btn-secondary btn-sm"
                    :disabled="!c.canShutdownAgent(a)"
                    @click="
                      c.openModal('shutdownAgent', {
                        id: a.id,
                        generation: a.generation,
                      })
                    "
                  >
                    {{ t("agents.shutdownBtn") }}
                  </button>
                </div>
              </td>
            </tr>
          </tbody>
        </table>
      </div>
      <EmptyState
        v-else
        :title="t('agents.emptyTitle')"
        :description="t('agents.emptyDesc')"
      />
      <footer v-if="rows.length" class="table-pagination">
        <span role="status">
          {{
            t("agents.paginationStatus", {
              online: onlineCount,
              matched: rows.length,
              total: c.agents.length,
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
              :aria-label="t('agents.pageSizeAriaLabel')"
            >
              <option :value="25">
                {{ t("agents.pageSizeUnit", { n: 25 }) }}
              </option>
              <option :value="50">
                {{ t("agents.pageSizeUnit", { n: 50 }) }}
              </option>
              <option :value="100">
                {{ t("agents.pageSizeUnit", { n: 100 }) }}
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

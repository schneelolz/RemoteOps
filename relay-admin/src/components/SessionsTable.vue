<script setup lang="ts">
import { computed } from "vue";
import * as c from "../services/operations";
import { t } from "../i18n";
import EmptyState from "./EmptyState.vue";

type Session = (typeof c.sessions)[number];
defineProps<{
  rows: Session[];
  emptyTitle?: string;
  emptyDescription?: string;
  showClearFilters?: boolean;
}>();
defineEmits<{ clearFilters: [] }>();

const statusMeta = computed<Record<string, { label: string; cls: string }>>(
  () => ({
    ACTIVE: { label: t("common.status.active"), cls: "badge-online" },
    WAITING: { label: t("common.status.waiting"), cls: "badge-info" },
    DEGRADED: { label: t("common.status.degraded"), cls: "badge-degraded" },
    CLOSED: { label: t("common.status.closed"), cls: "badge-offline" },
  }),
);

function value(row: Session, key: string) {
  const controllerDisplay =
    row.controllerHostname && row.controllerHostname !== "-"
      ? row.controllerHostname
      : row.controllerName && row.controllerName !== "None"
        ? row.controllerName
        : "-";
  const values: Record<string, unknown> = {
    connectionStatus: row.status,
    agentHostname: row.agentName,
    agentMacAddress: row.agentMacAddress,
    controller: controllerDisplay,
    controllerMacAddress: row.controllerMacAddress,
    controlMode: t("sessions.controlModeDisplay", {
      permission: row.permissionLabel,
      mcp: row.mcpControlLabel,
    }),
    lastHeartbeat: row.lastHeartbeat,
    sessionId: row.id,
    agentId: row.agentId,
    humanController: row.humanController,
    ownerUuid: row.ownerUuid,
    connectTime: row.connectTime,
    activity: t("sessions.activityFormat", {
      approvals: row.pendingApprovals,
      requests: row.inflightRequests,
    }),
  };
  return values[key] ?? "-";
}

function isMonoKey(key: string) {
  return (
    key.toLowerCase().includes("id") ||
    key.toLowerCase().includes("mac") ||
    key === "ownerUuid"
  );
}
</script>
<template>
  <div v-if="rows.length" class="table-wrapper">
    <table class="ops-table">
      <thead>
        <tr>
          <th v-for="key in c.state.visibleColumns.sessions" :key="key">
            {{
              c.sessionColumnDefinitions.find((col) => col.key === key)?.label
            }}
          </th>
          <th>{{ t("common.actions") }}</th>
        </tr>
      </thead>
      <tbody>
        <tr
          v-for="row in rows"
          :key="row.id"
          :class="{ 'session-row-closed': row.isClosed }"
          @click="c.openSessionDrawer(row.id)"
        >
          <td v-for="key in c.state.visibleColumns.sessions" :key="key">
            <span
              v-if="key === 'connectionStatus'"
              class="badge"
              :class="statusMeta[row.status]?.cls || 'badge-offline'"
            >
              <span class="badge-dot" aria-hidden="true"></span>
              {{ statusMeta[row.status]?.label || row.status }}
            </span>
            <span
              v-else-if="key === 'controlMode'"
              class="control-mode"
              :class="
                row.permissionMode === 'full_access'
                  ? 'control-mode-full'
                  : 'control-mode-readonly'
              "
            >
              <span class="control-mode-dot" aria-hidden="true"></span>
              {{ value(row, key) }}
            </span>
            <strong
              v-else-if="key === 'agentHostname'"
              class="table-primary-text"
            >
              {{ value(row, key) }}
            </strong>
            <span v-else :class="{ 'font-mono': isMonoKey(key) }">
              {{ value(row, key) }}
            </span>
          </td>
          <td @click.stop>
            <div class="action-row">
              <button
                class="btn btn-secondary btn-sm"
                @click="c.openSessionDrawer(row.id)"
              >
                {{ t("common.details") }}
              </button>
              <button
                class="btn btn-secondary btn-sm"
                :disabled="row.isClosed || row.status === 'WAITING'"
                @click="
                  c.openModal('terminateSession', {
                    id: row.id,
                    agentName: row.agentName,
                  })
                "
              >
                {{ t("sessions.closeSessionBtn") }}
              </button>
            </div>
          </td>
        </tr>
      </tbody>
    </table>
  </div>
  <EmptyState
    v-else
    :title="emptyTitle || t('sessions.emptyDefaultTitle')"
    :description="emptyDescription || t('sessions.emptyDefaultDesc')"
  >
    <button
      v-if="showClearFilters"
      type="button"
      class="btn btn-secondary btn-sm empty-state-action"
      @click="$emit('clearFilters')"
    >
      {{ t("sessions.clearFiltersBtn") }}
    </button>
  </EmptyState>
</template>

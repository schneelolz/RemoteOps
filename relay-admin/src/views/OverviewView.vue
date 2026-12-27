<script setup lang="ts">
import { computed } from "vue";
import {
  Monitor,
  Radio,
  Plug,
  Clock,
  ArrowRight,
  Copy,
  Activity,
  Server,
} from "@lucide/vue";
import * as c from "../services/operations";
import { t } from "../i18n";
import SessionsTable from "../components/SessionsTable.vue";
import EmptyState from "../components/EmptyState.vue";

const metrics = computed(() => [
  {
    key: "agents",
    label: t("overview.metricOnlineAgents"),
    value: c.relayInfo.onlineAgents,
    sub: t("overview.metricOnlineAgentsSub", { count: c.agents.length }),
    tone: "online",
    icon: Monitor,
    to: "/agents",
  },
  {
    key: "sessions",
    label: t("overview.metricActiveSessions"),
    value: c.relayInfo.activeSessions,
    sub: t("overview.metricActiveSessionsSub", { count: c.sessions.length }),
    tone: "info",
    icon: Radio,
    to: "/sessions",
  },
  {
    key: "controllers",
    label: t("overview.metricControllers"),
    value: c.relayInfo.connectedControllers,
    sub: t("overview.metricControllersSub"),
    tone: "purple",
    icon: Plug,
    to: "/sessions",
  },
  {
    key: "approvals",
    label: t("overview.metricPendingApprovals"),
    value: c.relayInfo.pendingApprovals,
    sub:
      c.relayInfo.pendingApprovals > 0
        ? t("overview.metricPendingApprovalsHas")
        : t("overview.metricPendingApprovalsNone"),
    tone: c.relayInfo.pendingApprovals > 0 ? "degraded" : "neutral",
    icon: Clock,
    to: "/sessions",
  },
]);

const activeSessions = computed(() =>
  c.sessions.filter((s) => s.status === "ACTIVE").slice(0, 5),
);
const emptySessions = computed(() => c.sessionEmptyState(false));

function onMetricClick(to: string) {
  if (to === "/sessions") {
    c.clearSessionFilters();
  }
}
</script>
<template>
  <div class="content-container">
    <header class="page-header">
      <div>
        <h1 class="page-title" tabindex="-1">{{ t("overview.title") }}</h1>
        <p class="page-desc">{{ t("overview.desc") }}</p>
      </div>
      <div class="page-header-actions">
        <RouterLink to="/agents" class="btn btn-secondary btn-sm">{{
          t("overview.manageAgents")
        }}</RouterLink>
        <RouterLink to="/mcp" class="btn btn-primary btn-sm">{{
          t("overview.mcpAccess")
        }}</RouterLink>
      </div>
    </header>

    <div class="metrics-grid">
      <RouterLink
        v-for="metric in metrics"
        :key="metric.key"
        :to="metric.to"
        class="card stat-card stat-card-link"
        @click="onMetricClick(metric.to)"
      >
        <div class="stat-header">
          <span>{{ metric.label }}</span>
          <span
            class="stat-icon-wrap"
            :class="'stat-icon-' + metric.tone"
            aria-hidden="true"
          >
            <component :is="metric.icon" :size="16" />
          </span>
        </div>
        <strong class="stat-value">{{ metric.value }}</strong>
        <div class="stat-footer">
          <span>{{ metric.sub }}</span>
          <ArrowRight :size="14" class="stat-arrow" aria-hidden="true" />
        </div>
      </RouterLink>
    </div>

    <div class="overview-split">
      <section class="card">
        <div class="card-header-row">
          <h2 class="section-title">
            <Server :size="18" aria-hidden="true" />
            <span>{{ t("overview.relayStatusTitle") }}</span>
          </h2>
          <span
            class="badge"
            :class="c.state.api.connected ? 'badge-online' : 'badge-danger'"
          >
            <span class="badge-dot" aria-hidden="true"></span>
            {{
              c.state.api.connected
                ? t("common.status.online")
                : t("common.status.abnormal")
            }}
          </span>
        </div>
        <div class="key-value-list">
          <div class="kv-item">
            <span class="kv-label">{{ t("overview.versionLabel") }}</span>
            <span class="kv-value font-mono">{{ c.relayInfo.version }}</span>
          </div>
          <div class="kv-item">
            <span class="kv-label">{{ t("overview.uptimeLabel") }}</span>
            <span class="kv-value">{{ c.relayInfo.uptime }}</span>
          </div>
          <div class="kv-item">
            <span class="kv-label">{{ t("overview.inFlightLabel") }}</span>
            <span class="kv-value font-mono">{{
              c.relayInfo.inFlightRequests
            }}</span>
          </div>
          <div class="kv-item">
            <span class="kv-label">{{ t("overview.ownerLabel") }}</span>
            <button
              v-if="c.relayInfo.ownerUuid"
              type="button"
              class="copyable-text"
              :title="t('overview.copyOwnerTitle')"
              @click="c.copyToClipboard(c.relayInfo.ownerUuid, 'Owner UUID')"
            >
              <span>{{ c.formatMaskedUuid(c.relayInfo.ownerUuid) }}</span>
              <Copy :size="13" aria-hidden="true" />
            </button>
            <span v-else class="kv-value font-mono">-</span>
          </div>
        </div>
      </section>

      <section class="card">
        <div class="card-header-row">
          <h2 class="section-title">
            <Activity :size="18" aria-hidden="true" />
            <span>{{ t("overview.recentEventsTitle") }}</span>
          </h2>
          <RouterLink to="/audit" class="btn btn-ghost btn-sm">{{
            t("overview.allAudit")
          }}</RouterLink>
        </div>
        <ul v-if="c.recentEvents.length" class="event-list">
          <li v-for="(event, i) in c.recentEvents" :key="i" class="event-row">
            <span
              class="badge badge-compact"
              :class="
                event.badge === 'online' ? 'badge-online' : 'badge-danger'
              "
            >
              {{ event.type }}
            </span>
            <span class="event-desc">{{ event.desc }}</span>
            <time class="event-time font-mono">{{ event.time }}</time>
          </li>
        </ul>
        <EmptyState
          v-else
          :title="t('overview.noEventsTitle')"
          :description="t('overview.noEventsDesc')"
        />
      </section>
    </div>

    <section class="table-container">
      <div class="table-header-bar">
        <div>
          <h2 class="section-title">{{ t("overview.activeSessionsTitle") }}</h2>
          <p class="table-helper-text">
            {{ t("overview.activeSessionsHint") }}
          </p>
        </div>
        <RouterLink to="/sessions" class="btn btn-secondary btn-sm">{{
          t("overview.viewAll")
        }}</RouterLink>
      </div>
      <SessionsTable
        :rows="activeSessions"
        :empty-title="emptySessions.title"
        :empty-description="emptySessions.description"
      />
    </section>
  </div>
</template>

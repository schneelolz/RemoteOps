<script setup lang="ts">
import { computed, nextTick, onBeforeUnmount, watch } from "vue";
import { Copy, X } from "@lucide/vue";
import * as c from "../services/operations";
import { t } from "../i18n";

const fieldKeys = new Set([
  "hostname",
  "agentName",
  "macAddress",
  "os",
  "permissionLabel",
  "relayPermissionLabel",
  "mcpControlLabel",
  "sessionId",
  "heartbeat",
  "lease",
  "ready",
  "everPaired",
  "controllerHostname",
  "controllerMacAddress",
  "agentMacAddress",
  "controllerInstanceId",
  "controllerType",
  "controllerName",
  "humanController",
  "ownerUuid",
  "role",
  "connectTime",
  "leaseExpire",
  "leaseExpiresAt",
  "codeConfigured",
  "isClosed",
  "agentStatus",
  "supportsAgentShutdown",
  "agentGeneration",
  "pendingApprovals",
  "inflightRequests",
  "agentId",
  "lastHeartbeat",
  "generation",
  "status",
]);

const item = computed(
  () => c.state.activeDrawerAgent || c.state.activeDrawerSession,
);
const isAgent = computed(() => !!c.state.activeDrawerAgent);
const fields = computed(() =>
  item.value
    ? Object.entries(item.value).filter(([key]) => fieldKeys.has(key))
    : [],
);

function fieldLabel(key: string) {
  return fieldKeys.has(key) ? t(`drawer.fields.${key}`) : key;
}

function isMono(key: string) {
  return (
    key.toLowerCase().includes("id") ||
    key.toLowerCase().includes("mac") ||
    key === "ownerUuid"
  );
}

let previous: HTMLElement | null = null;
watch(item, async (value) => {
  if (value) {
    previous = document.activeElement as HTMLElement;
    await nextTick();
    document.querySelector<HTMLElement>("#drawer-panel button")?.focus();
  } else if (previous?.isConnected) previous.focus();
});
function keys(event: KeyboardEvent) {
  if (!item.value || c.state.activeModal) return;
  if (event.key === "Escape") {
    event.preventDefault();
    c.closeDrawer();
  }
  if (event.key === "Tab") {
    const focusables = [
      ...(document.querySelectorAll<HTMLElement>(
        "#drawer-panel button:not(:disabled),#drawer-panel a",
      ) || []),
    ];
    const first = focusables[0],
      last = focusables.at(-1);
    if (event.shiftKey && document.activeElement === first) {
      event.preventDefault();
      last?.focus();
    } else if (!event.shiftKey && document.activeElement === last) {
      event.preventDefault();
      first?.focus();
    }
  }
}
document.addEventListener("keydown", keys);
onBeforeUnmount(() => document.removeEventListener("keydown", keys));
</script>
<template>
  <Teleport to="body">
    <div
      v-if="item"
      class="drawer-backdrop open"
      id="drawer-backdrop"
      @click.self="c.closeDrawer()"
    >
      <section
        class="drawer-panel open"
        id="drawer-panel"
        role="dialog"
        aria-modal="true"
        aria-labelledby="drawer-title"
      >
        <header class="drawer-header">
          <div class="drawer-title-wrap">
            <h2 id="drawer-title">
              {{ isAgent ? t("drawer.agentTitle") : t("drawer.sessionTitle") }}
            </h2>
            <p class="font-mono text-break table-secondary-text">
              {{ item.id }}
            </p>
          </div>
          <button
            class="btn btn-ghost btn-sm"
            :aria-label="t('common.closeDetails')"
            @click="c.closeDrawer()"
          >
            <X :size="18" aria-hidden="true" />
          </button>
        </header>
        <div class="drawer-body">
          <dl class="tools-facts drawer-facts">
            <template v-for="[key, value] in fields" :key="key">
              <dt>{{ fieldLabel(key) }}</dt>
              <dd :class="{ 'font-mono': isMono(key) }">
                {{
                  typeof value === "boolean"
                    ? value
                      ? t("common.yes")
                      : t("common.no")
                    : (value ?? "-")
                }}
              </dd>
            </template>
          </dl>
        </div>
        <footer class="modal-footer">
          <button
            class="btn btn-secondary"
            @click="
              c.copyToClipboard(item.id, isAgent ? 'Agent ID' : 'Session ID')
            "
          >
            <Copy :size="15" aria-hidden="true" />
            <span>{{ t("drawer.copyIdBtn") }}</span>
          </button>
          <template
            v-if="!isAgent && !item.isClosed && item.status !== 'WAITING'"
          >
            <button
              class="btn btn-secondary"
              @click="
                c.openModal('terminateSession', {
                  id: item.id,
                  agentName: item.agentName,
                })
              "
            >
              {{ t("drawer.closeSessionBtn") }}
            </button>
            <button
              class="btn btn-danger"
              @click="
                c.openModal('emergencyStop', {
                  id: item.id,
                  agentName: item.agentName,
                })
              "
            >
              {{ t("drawer.emergencyStopBtn") }}
            </button>
          </template>
          <button
            v-if="isAgent && c.canShutdownAgent(item)"
            class="btn btn-danger"
            @click="
              c.openModal('shutdownAgent', {
                id: item.id,
                generation: item.generation,
              })
            "
          >
            {{ t("drawer.shutdownAgentBtn") }}
          </button>
        </footer>
      </section>
    </div>
  </Teleport>
</template>

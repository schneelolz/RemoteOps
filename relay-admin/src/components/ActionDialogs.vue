<script setup lang="ts">
import { computed, ref, watch } from "vue";
import * as c from "../services/operations";
import { t } from "../i18n";
import ModalShell from "./ModalShell.vue";
import ToolEditor from "./ToolEditor.vue";
import ToolDetails from "./ToolDetails.vue";

const kind = computed(() => c.state.activeModal),
  data = computed(() => c.state.modalTargetData),
  stop = ref("");

watch(kind, () => {
  stop.value = "";
});

const title = computed(() => {
  const titles: Record<string, string> = {
    mcpCreate: t("dialogs.titles.mcpCreate"),
    mcpFresh: t("dialogs.titles.mcpFresh"),
    mcpRename: t("dialogs.titles.mcpRename"),
    mcpRevoke: t("dialogs.titles.mcpRevoke"),
    mcpLegacyDisable: t("dialogs.titles.mcpLegacyDisable"),
    terminateSession: t("dialogs.titles.terminateSession"),
    emergencyStop: t("dialogs.titles.emergencyStop"),
    shutdownAgent: t("dialogs.titles.shutdownAgent"),
    shutdownAgents: t("dialogs.titles.shutdownAgents"),
    purgeClosedSessions: t("dialogs.titles.purgeClosedSessions"),
  };
  return titles[kind.value as string] || t("dialogs.defaultTitle");
});

const renameBusy = computed(
  () =>
    !!data.value &&
    c.state.mcp.renaming.has(`${data.value.kind}:${data.value.id}`),
);
</script>
<template>
  <ToolDetails v-if="kind === 'toolDetails'" />
  <ToolEditor v-else-if="kind?.startsWith('toolCenter')" />
  <ModalShell
    v-else-if="kind"
    :title="title"
    :busy="
      c.state.shutdownBusy || renameBusy === true || c.state.mcp.policySaving
    "
    @close="c.closeModal()"
  >
    <template v-if="kind === 'mcpCreate'">
      <form @submit="c.createMcpSetup">
        <div class="modal-body">
          <p>{{ t("dialogs.mcpCreate.desc") }}</p>
          <div class="input-group">
            <label class="input-label" for="mcp-setup-name">{{
              t("dialogs.mcpCreate.nameLabel")
            }}</label>
            <input
              id="mcp-setup-name"
              v-model="c.state.mcp.setupName"
              class="input"
              :placeholder="t('dialogs.mcpCreate.namePlaceholder')"
              :disabled="c.state.mcp.creating"
            />
          </div>
          <div class="input-group">
            <label class="input-label" for="mcp-setup-expiry">{{
              t("dialogs.mcpCreate.expiryLabel")
            }}</label>
            <select
              id="mcp-setup-expiry"
              v-model="c.state.mcp.setupExpiry"
              class="select"
              :disabled="c.state.mcp.creating"
            >
              <option :value="1">{{ t("dialogs.mcpCreate.expiry1h") }}</option>
              <option :value="24">
                {{ t("dialogs.mcpCreate.expiry24h") }}
              </option>
              <option :value="168">
                {{ t("dialogs.mcpCreate.expiry7d") }}
              </option>
            </select>
          </div>
          <p class="mcp-note">{{ t("dialogs.mcpCreate.note") }}</p>
          <p v-if="c.state.mcp.modalError" class="mcp-error" role="alert">
            {{ c.state.mcp.modalError }}
          </p>
        </div>
        <footer class="modal-footer">
          <button
            type="button"
            class="btn btn-secondary"
            @click="c.closeModal()"
          >
            {{ t("common.cancel") }}
          </button>
          <button
            type="submit"
            class="btn btn-primary"
            :disabled="c.state.mcp.createAttempted"
          >
            {{
              c.state.mcp.creating
                ? t("dialogs.mcpCreate.generating")
                : c.state.mcp.createAttempted
                  ? t("dialogs.mcpCreate.checkRecords")
                  : t("dialogs.mcpCreate.submit")
            }}
          </button>
        </footer>
      </form>
    </template>

    <template v-else-if="kind === 'mcpFresh' && c.state.mcp.freshSetup">
      <div class="modal-body">
        <div class="mcp-notice">
          <strong>{{ t("dialogs.mcpFresh.onceHeading") }}</strong>
          <p>{{ t("dialogs.mcpFresh.onceDesc") }}</p>
        </div>
        <div class="input-group">
          <label for="mcp-setup-code" class="input-label">{{
            t("dialogs.mcpFresh.codeLabel")
          }}</label>
          <textarea
            id="mcp-setup-code"
            class="input font-mono mcp-setup-code"
            readonly
            autocomplete="off"
            rows="6"
            :value="c.state.mcp.freshSetup.setup_code"
          />
        </div>
        <p class="mcp-note">
          {{
            t("dialogs.mcpFresh.expiresAt", {
              date: c.formatApiDate(c.state.mcp.freshSetup.setup.expires_at),
            })
          }}
        </p>
      </div>
      <footer class="modal-footer">
        <button class="btn btn-secondary" @click="c.downloadMcpSetup()">
          {{ t("dialogs.mcpFresh.downloadBtn") }}
        </button>
        <button class="btn btn-primary" @click="c.copyMcpSetupCode()">
          {{ t("dialogs.mcpFresh.copyBtn") }}
        </button>
        <button class="btn btn-secondary" @click="c.closeModal()">
          {{ t("dialogs.mcpFresh.doneClearBtn") }}
        </button>
      </footer>
    </template>

    <template v-else-if="kind === 'mcpRename' && data">
      <form @submit="c.renameMcpClient">
        <div class="modal-body">
          <div class="input-group">
            <label for="mcp-client-name" class="input-label">{{
              t("dialogs.mcpRename.nameLabel")
            }}</label>
            <input
              id="mcp-client-name"
              v-model="data.name"
              class="input"
              :placeholder="t('dialogs.mcpRename.namePlaceholder')"
              :disabled="renameBusy"
            />
          </div>
          <p class="mcp-note">{{ t("dialogs.mcpRename.note") }}</p>
          <p v-if="c.state.mcp.modalError" role="alert" class="mcp-error">
            {{ c.state.mcp.modalError }}
          </p>
        </div>
        <footer class="modal-footer">
          <button
            type="button"
            class="btn btn-secondary"
            @click="c.closeModal()"
          >
            {{ t("common.cancel") }}
          </button>
          <button type="submit" class="btn btn-primary" :disabled="renameBusy">
            {{
              renameBusy ? t("common.saving") : t("dialogs.mcpRename.saveBtn")
            }}
          </button>
        </footer>
      </form>
    </template>

    <template v-else-if="kind === 'mcpRevoke' && data">
      <div class="modal-body">
        <div class="modal-target-card">
          <strong>{{ data.name }}</strong>
          <p class="font-mono text-break table-secondary-text">{{ data.id }}</p>
        </div>
        <p>
          {{
            data.kind === "setups"
              ? t("dialogs.mcpRevoke.setupDesc")
              : t("dialogs.mcpRevoke.clientDesc")
          }}
        </p>
        <p v-if="c.state.mcp.modalError" role="alert" class="mcp-error">
          {{ c.state.mcp.modalError }}
        </p>
      </div>
      <footer class="modal-footer">
        <button class="btn btn-secondary" @click="c.closeModal()">
          {{ t("common.cancel") }}
        </button>
        <button
          class="btn btn-danger"
          :disabled="c.state.mcp.revoking.has(data.kind + ':' + data.id)"
          @click="c.confirmMcpRevoke()"
        >
          {{ t("dialogs.mcpRevoke.confirmBtn") }}
        </button>
      </footer>
    </template>

    <template v-else-if="kind === 'mcpLegacyDisable'">
      <div class="modal-body">
        <p class="mcp-notice">{{ t("dialogs.mcpLegacyDisable.notice") }}</p>
      </div>
      <footer class="modal-footer">
        <button class="btn btn-secondary" @click="c.closeModal()">
          {{ t("common.cancel") }}
        </button>
        <button
          class="btn btn-danger"
          :disabled="c.state.mcp.policySaving"
          @click="c.saveMcpAccessPolicy(false)"
        >
          {{ t("dialogs.mcpLegacyDisable.confirmBtn") }}
        </button>
      </footer>
    </template>

    <template v-else-if="kind === 'terminateSession'">
      <div class="modal-body">
        <p>{{ t("dialogs.terminateSession.desc") }}</p>
        <div class="modal-target-card">
          <strong>{{ data?.agentName }}</strong>
          <p class="font-mono text-break table-secondary-text">
            {{ data?.id }}
          </p>
        </div>
      </div>
      <footer class="modal-footer">
        <button class="btn btn-secondary" @click="c.closeModal()">
          {{ t("common.cancel") }}
        </button>
        <button class="btn btn-danger" @click="c.confirmTerminateSession()">
          {{ t("dialogs.terminateSession.confirmBtn") }}
        </button>
      </footer>
    </template>

    <template v-else-if="kind === 'emergencyStop'">
      <div class="modal-body">
        <p class="mcp-error">{{ t("dialogs.emergencyStop.warning") }}</p>
        <div class="modal-target-card">
          <strong>{{ data?.agentName }}</strong>
          <p class="font-mono text-break table-secondary-text">
            {{ data?.id }}
          </p>
        </div>
        <div class="input-group">
          <label for="emergency-stop-confirmation" class="input-label">{{
            t("dialogs.emergencyStop.inputLabel")
          }}</label>
          <input
            id="emergency-stop-confirmation"
            v-model="stop"
            class="input font-mono"
            placeholder="STOP"
            autocomplete="off"
          />
        </div>
      </div>
      <footer class="modal-footer">
        <button class="btn btn-secondary" @click="c.closeModal()">
          {{ t("common.cancel") }}
        </button>
        <button
          class="btn btn-danger"
          :disabled="stop.trim() !== 'STOP'"
          @click="c.confirmEmergencyStop()"
        >
          {{ t("dialogs.emergencyStop.confirmBtn") }}
        </button>
      </footer>
    </template>

    <template v-else-if="kind === 'shutdownAgents' || kind === 'shutdownAgent'">
      <div class="modal-body">
        <p>
          {{
            t("dialogs.shutdownAgent.desc", {
              count: data?.targets?.length || 0,
            })
          }}
        </p>
        <p v-if="data?.all" class="mcp-notice">
          {{ t("dialogs.shutdownAgent.allNotice") }}
        </p>
        <div class="shutdown-target-list">
          <div
            v-for="target in data?.targets"
            :key="target.id"
            class="shutdown-target"
          >
            <strong>{{ target.hostname }}</strong>
            <span class="font-mono table-secondary-text">{{ target.id }}</span>
          </div>
        </div>
        <div v-if="data?.results" class="shutdown-target-list">
          <div
            v-for="result in data.results"
            :key="result.id"
            class="shutdown-result"
          >
            <strong>{{ result.hostname }}</strong
            >: {{ result.message }}
          </div>
        </div>
        <p v-if="data?.refreshError" class="mcp-error">
          {{ t("dialogs.shutdownAgent.refreshError") }}
        </p>
      </div>
      <footer class="modal-footer">
        <button
          class="btn btn-secondary"
          :disabled="c.state.shutdownBusy"
          @click="c.closeModal()"
        >
          {{ data?.results ? t("common.done") : t("common.cancel") }}
        </button>
        <button
          v-if="!data?.results"
          class="btn btn-danger"
          :disabled="c.state.shutdownBusy"
          @click="c.confirmShutdownAgent()"
        >
          {{ t("dialogs.shutdownAgent.confirmBtn") }}
        </button>
      </footer>
    </template>

    <template v-else-if="kind === 'purgeClosedSessions'">
      <div class="modal-body">
        <p>{{ t("dialogs.purgeClosedSessions.desc") }}</p>
      </div>
      <footer class="modal-footer">
        <button class="btn btn-secondary" @click="c.closeModal()">
          {{ t("common.cancel") }}
        </button>
        <button class="btn btn-danger" @click="c.confirmPurgeClosedSessions()">
          {{ t("dialogs.purgeClosedSessions.confirmBtn") }}
        </button>
      </footer>
    </template>
  </ModalShell>
</template>

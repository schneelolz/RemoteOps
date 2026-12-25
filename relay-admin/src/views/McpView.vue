<script setup lang="ts">
import { computed, ref, watch } from "vue";
import McpDeviceGrants from "../components/McpDeviceGrants.vue";
import { Plus, ShieldAlert, KeyRound, ChevronDown } from "@lucide/vue";
import * as c from "../services/operations";
import { t } from "../i18n";
import EmptyState from "../components/EmptyState.vue";

const setupStateMeta = computed<Record<string, { label: string; cls: string }>>(
  () => ({
    pending: { label: t("mcp.setupStates.pending"), cls: "badge-info" },
    redeemed: { label: t("mcp.setupStates.redeemed"), cls: "badge-online" },
    expired: { label: t("mcp.setupStates.expired"), cls: "badge-degraded" },
    revoked: { label: t("mcp.setupStates.revoked"), cls: "badge-danger" },
  }),
);

const selectedInstallation = ref("");
const configExpanded = ref(false);
const activeTab = ref<"clients" | "setups">("clients");
const tabInitialized = ref(false);
const keyword = ref("");
const statusFilter = ref("all");
const page = ref(1);
const pageSize = ref(25);

const grantClient = computed(() =>
  c.state.mcp.clients.find(
    (item) =>
      item.installation_id === selectedInstallation.value && !item.revoked,
  ),
);

const fields = computed(
  () =>
    [
      ["relay", t("mcp.fieldRelayLabel"), t("mcp.fieldRelayPlaceholder")],
      [
        "server_name",
        t("mcp.fieldServerNameLabel"),
        t("mcp.fieldServerNamePlaceholder"),
      ],
      [
        "enrollment_url",
        t("mcp.fieldEnrollmentUrlLabel"),
        t("mcp.fieldEnrollmentUrlPlaceholder"),
      ],
    ] as const,
);

const caFields = computed(
  () =>
    [
      ["relay_ca_pem", t("mcp.relayCaLabel")],
      ["enrollment_ca_pem", t("mcp.enrollmentCaLabel")],
    ] as const,
);

const isSettingsIncomplete = computed(() => {
  const draft = c.state.mcp.settingsDraft;
  if (!draft) return false;
  return (
    !String(draft.relay || "").trim() ||
    !String(draft.server_name || "").trim() ||
    !String(draft.enrollment_url || "").trim()
  );
});

const hasCustomCa = computed(() => {
  const draft = c.state.mcp.settingsDraft;
  return Boolean(
    draft &&
    (String(draft.relay_ca_pem || "").trim() ||
      String(draft.enrollment_ca_pem || "").trim()),
  );
});

const isConfigOpen = computed(
  () =>
    configExpanded.value ||
    c.state.mcp.settingsDirty ||
    isSettingsIncomplete.value,
);

function toggleConfig() {
  if (c.state.mcp.settingsDirty || isSettingsIncomplete.value) {
    configExpanded.value = true;
    return;
  }
  configExpanded.value = !configExpanded.value;
}

watch(
  () =>
    [
      c.state.mcp.loaded,
      c.state.mcp.clients.length,
      c.state.mcp.setups.length,
    ] as const,
  ([loaded, clientCount, setupCount]) => {
    if (loaded && !tabInitialized.value) {
      activeTab.value =
        clientCount === 0 && setupCount > 0 ? "setups" : "clients";
      tabInitialized.value = true;
    }
  },
  { immediate: true },
);

watch(
  () => [activeTab.value, keyword.value, statusFilter.value, pageSize.value],
  () => {
    page.value = 1;
  },
);

watch(activeTab, () => {
  statusFilter.value = "all";
});

const filteredClients = computed(() => {
  const q = keyword.value.trim().toLowerCase();
  return c.state.mcp.clients.filter((item) => {
    const matchText =
      !q ||
      [item.client_name, item.installation_id].some((v) =>
        String(v || "")
          .toLowerCase()
          .includes(q),
      );
    const matchStatus =
      statusFilter.value === "all" ||
      (statusFilter.value === "active" && !item.revoked) ||
      (statusFilter.value === "revoked" && item.revoked) ||
      (statusFilter.value === "tool_admin" &&
        !item.revoked &&
        item.tool_management);
    return matchText && matchStatus;
  });
});

const filteredSetups = computed(() => {
  const q = keyword.value.trim().toLowerCase();
  return c.state.mcp.setups.filter((item) => {
    const matchText =
      !q ||
      [item.client_name, item.grant_id, item.installation_id].some((v) =>
        String(v || "")
          .toLowerCase()
          .includes(q),
      );
    const matchStatus =
      statusFilter.value === "all" || item.state === statusFilter.value;
    return matchText && matchStatus;
  });
});

const activeTotal = computed(() =>
  activeTab.value === "clients"
    ? filteredClients.value.length
    : filteredSetups.value.length,
);

const totalPages = computed(() =>
  Math.max(1, Math.ceil(activeTotal.value / pageSize.value)),
);

const currentPage = computed(() =>
  Math.min(totalPages.value, Math.max(1, page.value)),
);

const pagedClients = computed(() =>
  filteredClients.value.slice(
    (currentPage.value - 1) * pageSize.value,
    currentPage.value * pageSize.value,
  ),
);

const pagedSetups = computed(() =>
  filteredSetups.value.slice(
    (currentPage.value - 1) * pageSize.value,
    currentPage.value * pageSize.value,
  ),
);
</script>
<template>
  <div
    class="content-container mcp-onboarding"
    :class="{ 'table-page-viewport': !isConfigOpen }"
  >
    <header class="page-header">
      <div>
        <h1 class="page-title" tabindex="-1">{{ t("mcp.title") }}</h1>
        <p class="page-desc">{{ t("mcp.desc") }}</p>
      </div>
      <div class="page-header-actions">
        <button
          id="mcp-new-setup"
          class="btn btn-primary btn-sm"
          :disabled="
            !c.state.mcp.settings ||
            c.state.mcp.settingsDirty ||
            c.state.mcp.loading ||
            c.state.mcp.saving
          "
          @click="c.openMcpSetup()"
        >
          <Plus :size="15" aria-hidden="true" />
          <span>{{ t("mcp.newSetupBtn") }}</span>
        </button>
      </div>
    </header>

    <p v-if="c.state.mcp.error" class="mcp-error" role="alert">
      {{ c.state.mcp.error }}
    </p>

    <section class="card compact-policy-bar">
      <div class="compact-policy-main">
        <h2 class="compact-policy-title">
          <ShieldAlert :size="16" aria-hidden="true" />
          <span>{{ t("mcp.legacyPolicyTitle") }}</span>
        </h2>
        <span
          v-if="c.state.mcp.policyLoaded"
          class="badge"
          :class="
            c.state.mcp.accessPolicy?.allow_legacy_token
              ? 'badge-degraded'
              : 'badge-online'
          "
        >
          {{
            c.state.mcp.accessPolicy?.allow_legacy_token
              ? t("mcp.legacyCompatOn")
              : t("mcp.legacyIndependentOnly")
          }}
        </span>
        <span class="compact-policy-hint">
          {{ t("mcp.legacyPolicyHint") }}
        </span>
      </div>
      <label class="tool-permission permission-pill">
        <input
          type="checkbox"
          role="switch"
          :checked="c.state.mcp.accessPolicy?.allow_legacy_token === true"
          :disabled="!c.state.mcp.policyLoaded || c.state.mcp.policySaving"
          @change="
            c.requestMcpAccessPolicy(
              ($event.target as HTMLInputElement).checked,
            )
          "
        />
        <span>{{ t("mcp.allowLegacySwitch") }}</span>
      </label>
      <p v-if="c.state.mcp.policyError" class="mcp-error compact-policy-error">
        {{ c.state.mcp.policyError }}
      </p>
    </section>

    <section
      v-if="c.state.mcp.settingsDraft"
      class="card collapsible-card"
      :class="{ 'is-open': isConfigOpen }"
    >
      <button
        type="button"
        class="collapsible-header"
        :aria-expanded="isConfigOpen"
        aria-controls="mcp-settings-panel"
        @click="toggleConfig"
      >
        <div class="collapsible-header-main">
          <span class="compact-policy-title">
            <KeyRound :size="16" aria-hidden="true" />
            <span>{{ t("mcp.configTitle") }}</span>
          </span>
          <span v-if="c.state.mcp.settingsDirty" class="badge badge-degraded">{{
            t("common.unsavedChanges")
          }}</span>
          <span v-else-if="isSettingsIncomplete" class="badge badge-danger">{{
            t("mcp.configUnconfigured")
          }}</span>
          <div v-if="!isConfigOpen" class="collapsible-summary">
            <span class="summary-chip font-mono">
              Relay: <strong>{{ c.state.mcp.settingsDraft.relay }}</strong>
            </span>
            <span class="summary-chip font-mono">
              TLS: <strong>{{ c.state.mcp.settingsDraft.server_name }}</strong>
            </span>
            <span class="summary-chip">
              CA:
              <strong>{{
                hasCustomCa ? t("mcp.customCa") : t("mcp.systemCa")
              }}</strong>
            </span>
          </div>
        </div>
        <span class="collapsible-toggle-label">
          <span>{{
            isConfigOpen ? t("mcp.collapseConfig") : t("mcp.expandConfig")
          }}</span>
          <ChevronDown
            :size="16"
            class="collapsible-chevron"
            aria-hidden="true"
          />
        </span>
      </button>

      <form
        v-show="isConfigOpen"
        id="mcp-settings-panel"
        class="collapsible-body"
        @submit="c.saveMcpSettings"
      >
        <fieldset class="tools-fields" :disabled="c.state.mcp.saving">
          <div class="mcp-endpoint-grid">
            <div
              v-for="(field, index) in fields"
              :key="field[0]"
              class="input-group"
              :class="{ 'mcp-full-width': index === 2 }"
            >
              <label class="input-label" :for="'mcp-' + field[0]">{{
                field[1]
              }}</label>
              <input
                :id="'mcp-' + field[0]"
                class="input font-mono"
                :placeholder="field[2]"
                :value="c.state.mcp.settingsDraft[field[0]]"
                @input="
                  c.updateMcpSetting(
                    field[0],
                    ($event.target as HTMLInputElement).value,
                  )
                "
              />
            </div>
          </div>

          <details class="mcp-trust-details">
            <summary>{{ t("mcp.caDetailsSummary") }}</summary>
            <div class="mcp-ca-grid">
              <div
                v-for="field in caFields"
                :key="field[0]"
                class="input-group"
              >
                <label class="input-label" :for="'mcp-' + field[0]">{{
                  field[1]
                }}</label>
                <textarea
                  :id="'mcp-' + field[0]"
                  class="input font-mono mcp-pem"
                  rows="5"
                  :placeholder="t('mcp.caPlaceholder')"
                  :value="c.state.mcp.settingsDraft[field[0]]"
                  @input="
                    c.updateMcpSetting(
                      field[0],
                      ($event.target as HTMLTextAreaElement).value,
                    )
                  "
                />
              </div>
            </div>
          </details>

          <div class="mcp-form-actions">
            <p class="mcp-note">
              {{
                c.state.mcp.settingsDirty
                  ? t("mcp.dirtyNote")
                  : t("mcp.savedNote")
              }}
            </p>
            <button type="submit" class="btn btn-primary btn-sm">
              {{
                c.state.mcp.saving ? t("common.saving") : t("mcp.saveConfigBtn")
              }}
            </button>
          </div>
        </fieldset>
      </form>
    </section>

    <section class="table-container" aria-labelledby="mcp-clients-title">
      <div class="console-tabs-bar">
        <div
          class="console-tabs"
          role="tablist"
          :aria-label="t('mcp.tabsAriaLabel')"
        >
          <button
            id="mcp-clients-title"
            type="button"
            role="tab"
            class="console-tab"
            :class="{ active: activeTab === 'clients' }"
            :aria-selected="activeTab === 'clients'"
            @click="activeTab = 'clients'"
          >
            <span>{{ t("mcp.tabClients") }}</span>
            <span class="console-tab-count">{{
              c.state.mcp.clients.length
            }}</span>
          </button>
          <button
            type="button"
            role="tab"
            class="console-tab"
            :class="{ active: activeTab === 'setups' }"
            :aria-selected="activeTab === 'setups'"
            @click="activeTab = 'setups'"
          >
            <span>{{ t("mcp.tabSetups") }}</span>
            <span class="console-tab-count">{{
              c.state.mcp.setups.length
            }}</span>
          </button>
        </div>

        <div class="console-tab-filters">
          <label class="sr-only" for="mcp-table-search">{{
            t("mcp.searchLabel")
          }}</label>
          <input
            id="mcp-table-search"
            v-model="keyword"
            class="input"
            type="search"
            :placeholder="
              activeTab === 'clients'
                ? t('mcp.searchClientsPlaceholder')
                : t('mcp.searchSetupsPlaceholder')
            "
          />
          <label class="sr-only" for="mcp-table-status">{{
            t("mcp.statusFilterLabel")
          }}</label>
          <select
            v-if="activeTab === 'clients'"
            id="mcp-table-status"
            v-model="statusFilter"
            class="select"
          >
            <option value="all">{{ t("mcp.clientFilterAll") }}</option>
            <option value="active">{{ t("mcp.clientFilterActive") }}</option>
            <option value="tool_admin">
              {{ t("mcp.clientFilterToolAdmin") }}
            </option>
            <option value="revoked">{{ t("mcp.clientFilterRevoked") }}</option>
          </select>
          <select
            v-else
            id="mcp-table-status"
            v-model="statusFilter"
            class="select"
          >
            <option value="all">{{ t("common.allStatuses") }}</option>
            <option value="pending">{{ t("mcp.setupStates.pending") }}</option>
            <option value="redeemed">
              {{ t("mcp.setupStates.redeemed") }}
            </option>
            <option value="expired">{{ t("mcp.setupStates.expired") }}</option>
            <option value="revoked">{{ t("mcp.setupStates.revoked") }}</option>
          </select>
        </div>
      </div>

      <template v-if="activeTab === 'clients'">
        <div v-if="pagedClients.length" class="table-wrapper">
          <table class="ops-table mcp-table mcp-clients-table">
            <thead>
              <tr>
                <th>{{ t("mcp.clients.colClientInstance") }}</th>
                <th>{{ t("mcp.clients.colCredentialStatus") }}</th>
                <th>{{ t("mcp.clients.colPermissions") }}</th>
                <th>{{ t("mcp.clients.colRegisteredAt") }}</th>
                <th>{{ t("mcp.clients.colLastSeen") }}</th>
                <th>{{ t("common.actions") }}</th>
              </tr>
            </thead>
            <tbody>
              <tr v-for="item in pagedClients" :key="item.installation_id">
                <td>
                  <strong class="table-primary-text">{{
                    item.client_name || t("mcp.clients.unnamed")
                  }}</strong>
                  <div class="font-mono table-secondary-text">
                    {{ item.installation_id }}
                  </div>
                </td>
                <td :data-label="t('mcp.clients.colCredentialStatus')">
                  <span
                    class="badge"
                    :class="item.revoked ? 'badge-danger' : 'badge-online'"
                  >
                    <span class="badge-dot" aria-hidden="true"></span>
                    {{
                      item.revoked
                        ? t("common.status.revoked")
                        : t("mcp.clients.credentialActive")
                    }}
                  </span>
                </td>
                <td>
                  <div class="table-primary-text">
                    {{
                      item.tool_management
                        ? t("mcp.clients.permStandardAndTool")
                        : t("mcp.clients.permStandard")
                    }}
                  </div>
                  <label class="tool-permission">
                    <input
                      type="checkbox"
                      role="switch"
                      :aria-label="
                        t('mcp.clients.permAriaLabel', {
                          name: item.client_name || t('mcp.clients.unnamed'),
                        })
                      "
                      :checked="item.tool_management"
                      :disabled="
                        item.revoked ||
                        c.state.mcp.revoking.has(
                          'permission:' + item.installation_id,
                        )
                      "
                      @change="
                        c.saveToolManagementPermission(
                          item.installation_id,
                          ($event.target as HTMLInputElement).checked,
                        )
                      "
                    />
                    <span>{{
                      item.tool_management
                        ? t("mcp.clients.granted")
                        : t("mcp.clients.notGranted")
                    }}</span>
                  </label>
                </td>
                <td
                  class="font-mono"
                  :data-label="t('mcp.clients.colRegisteredAt')"
                >
                  {{ c.formatApiDate(item.created_at) }}
                </td>
                <td
                  class="font-mono"
                  :data-label="t('mcp.clients.colLastSeen')"
                >
                  {{
                    item.last_seen
                      ? c.formatApiDate(item.last_seen)
                      : t("mcp.clients.neverConnected")
                  }}
                </td>
                <td>
                  <div class="action-row">
                    <button
                      class="btn btn-secondary btn-sm"
                      :disabled="
                        c.state.mcp.renaming.has(
                          'clients:' + item.installation_id,
                        )
                      "
                      @click="c.openMcpRename('clients', item.installation_id)"
                    >
                      {{ t("mcp.clients.renameBtn") }}
                    </button>
                    <button
                      class="btn btn-secondary btn-sm"
                      :disabled="item.revoked || c.state.demoMode"
                      @click="selectedInstallation = item.installation_id"
                    >
                      {{ t("mcp.clients.deviceGrantsBtn") }}
                    </button>
                    <button
                      class="btn btn-secondary btn-sm"
                      :disabled="
                        item.revoked ||
                        c.state.mcp.revoking.has(
                          'clients:' + item.installation_id,
                        )
                      "
                      @click="c.openMcpRevoke('clients', item.installation_id)"
                    >
                      {{ t("mcp.clients.revokeBtn") }}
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
            c.state.mcp.clients.length
              ? t('mcp.clients.emptyFilteredTitle')
              : t('mcp.clients.emptyNoneTitle')
          "
          :description="
            c.state.mcp.clients.length
              ? t('mcp.clients.emptyFilteredDesc')
              : t('mcp.clients.emptyNoneDesc')
          "
        />
      </template>

      <template v-else>
        <div v-if="pagedSetups.length" class="table-wrapper">
          <table class="ops-table mcp-table">
            <thead>
              <tr>
                <th>{{ t("mcp.setups.colClientGrantId") }}</th>
                <th>{{ t("mcp.setups.colStatus") }}</th>
                <th>{{ t("mcp.setups.colCreatedAt") }}</th>
                <th>{{ t("mcp.setups.colExpiresAt") }}</th>
                <th>{{ t("mcp.setups.colInstallationId") }}</th>
                <th>{{ t("common.actions") }}</th>
              </tr>
            </thead>
            <tbody>
              <tr v-for="item in pagedSetups" :key="item.grant_id">
                <td>
                  <strong class="table-primary-text">{{
                    item.client_name || t("mcp.clients.unnamed")
                  }}</strong>
                  <div class="font-mono table-secondary-text">
                    {{ item.grant_id }}
                  </div>
                </td>
                <td>
                  <span
                    class="badge"
                    :class="setupStateMeta[item.state]?.cls || 'badge-offline'"
                  >
                    <span class="badge-dot" aria-hidden="true"></span>
                    {{
                      setupStateMeta[item.state]?.label || t("common.unknown")
                    }}
                  </span>
                </td>
                <td class="font-mono">
                  {{ c.formatApiDate(item.created_at) }}
                </td>
                <td class="font-mono">
                  {{ c.formatApiDate(item.expires_at) }}
                </td>
                <td class="font-mono">
                  {{ item.installation_id || t("mcp.setups.notRedeemed") }}
                </td>
                <td>
                  <div class="action-row">
                    <button
                      class="btn btn-secondary btn-sm"
                      :disabled="
                        c.state.mcp.renaming.has('setups:' + item.grant_id)
                      "
                      @click="c.openMcpRename('setups', item.grant_id)"
                    >
                      {{ t("mcp.clients.renameBtn") }}
                    </button>
                    <button
                      class="btn btn-secondary btn-sm"
                      :disabled="
                        item.state === 'revoked' ||
                        c.state.mcp.revoking.has('setups:' + item.grant_id)
                      "
                      @click="c.openMcpRevoke('setups', item.grant_id)"
                    >
                      {{ t("mcp.setups.revokeBtn") }}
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
            c.state.mcp.setups.length
              ? t('mcp.setups.emptyFilteredTitle')
              : t('mcp.setups.emptyNoneTitle')
          "
          :description="
            c.state.mcp.setups.length
              ? t('mcp.setups.emptyFilteredDesc')
              : t('mcp.setups.emptyNoneDesc')
          "
        />
      </template>

      <footer v-if="activeTotal > 0" class="table-pagination">
        <span role="status">
          {{
            t("mcp.paginationStatus", {
              prefix:
                activeTab === "clients"
                  ? t("mcp.clients.footerPrefix")
                  : t("mcp.setups.footerPrefix"),
              total: activeTotal,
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
              :aria-label="t('mcp.pageSizeAriaLabel')"
            >
              <option :value="25">
                {{ t("mcp.pageSizeUnit", { n: 25 }) }}
              </option>
              <option :value="50">
                {{ t("mcp.pageSizeUnit", { n: 50 }) }}
              </option>
              <option :value="100">
                {{ t("mcp.pageSizeUnit", { n: 100 }) }}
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

    <McpDeviceGrants
      v-if="grantClient"
      :key="grantClient.installation_id"
      :installation="grantClient.installation_id"
      :name="grantClient.client_name || t('mcp.clients.unnamed')"
      @close="selectedInstallation = ''"
    />
  </div>
</template>

<script setup lang="ts">
import { computed, onMounted, onBeforeUnmount, ref, watch } from "vue";
import ModalShell from "../components/ModalShell.vue";
import EmptyState from "../components/EmptyState.vue";
import { KeyRound, RefreshCw } from "@lucide/vue";
import { apiFetch, copyToClipboard, formatApiDate } from "../services/core";
import { state } from "../services/store";
import { t } from "../i18n";

type Grant = {
  grant_id: string;
  installation_id: string | null;
  client_name: string;
  state: string;
  expires_at: string;
};
type Device = {
  installation_id: string;
  client_name: string;
  device_until: string | null;
  revoked: boolean;
  last_seen: string | null;
};
const grants = ref<Grant[]>([]),
  devices = ref<Device[]>([]);
const issuing = ref(false);
const keyword = ref("");
const statusFilter = ref("all");
const page = ref(1);
const pageSize = ref(25);

type Row = { grant?: Grant; device?: Device };
const rows = computed<Row[]>(() => {
  const available = new Map(
    devices.value.map((device) => [device.installation_id, device]),
  );
  const joined: Row[] = grants.value.map((grant) => {
    const id = grant.installation_id;
    const device = id ? available.get(id) : undefined;
    if (id) available.delete(id);
    return { grant, device };
  });
  for (const device of available.values()) joined.push({ device });
  return joined;
});

function grantState(grant: Grant) {
  return grant.state === "pending" && Date.parse(grant.expires_at) <= now.value
    ? "expired"
    : grant.state;
}

function rowBadgeClass(grant?: Grant) {
  if (!grant) return "badge-online";
  const st = grantState(grant);
  if (st === "redeemed") return "badge-online";
  if (st === "pending") return "badge-info";
  if (st === "expired") return "badge-degraded";
  if (st === "revoked") return "badge-danger";
  return "badge-offline";
}

const filteredRows = computed(() => {
  const q = keyword.value.trim().toLowerCase();
  return rows.value.filter(({ grant, device }) => {
    const title =
      device?.client_name || grant?.client_name || t("human.unnamedDevice");
    const id = device?.installation_id || grant?.grant_id || "";
    const matchText =
      !q || title.toLowerCase().includes(q) || id.toLowerCase().includes(q);
    if (!matchText) return false;
    if (statusFilter.value === "all") return true;
    if (statusFilter.value === "active") {
      return Boolean(
        device &&
        !device.revoked &&
        (!device.device_until || Date.parse(device.device_until) > now.value),
      );
    }
    if (statusFilter.value === "pending") {
      return Boolean(grant && grantState(grant) === "pending");
    }
    if (statusFilter.value === "revoked") {
      return Boolean(
        device?.revoked || (grant && grantState(grant) === "revoked"),
      );
    }
    if (statusFilter.value === "expired") {
      return Boolean(
        (grant && grantState(grant) === "expired") ||
        (device &&
          !device.revoked &&
          device.device_until &&
          Date.parse(device.device_until) <= now.value),
      );
    }
    return true;
  });
});

const totalPages = computed(() =>
  Math.max(1, Math.ceil(filteredRows.value.length / pageSize.value)),
);
const currentPage = computed(() =>
  Math.min(totalPages.value, Math.max(1, page.value)),
);
const pagedRows = computed(() =>
  filteredRows.value.slice(
    (currentPage.value - 1) * pageSize.value,
    currentPage.value * pageSize.value,
  ),
);

watch(
  () => [keyword.value, statusFilter.value, pageSize.value],
  () => {
    page.value = 1;
  },
);

function closeIssue() {
  clearSecret();
  issuing.value = false;
  name.value = "";
  until.value = "";
  forever.value = false;
  hours.value = 24;
  error.value = "";
}
const name = ref(""),
  hours = ref(24),
  until = ref(""),
  forever = ref(false);
const editId = ref(""),
  editUntil = ref(""),
  editForever = ref(false);
const result = ref(""),
  error = ref(""),
  busy = ref(false);
const now = ref(Date.now());
let timer: number | undefined;
let secretGeneration = 0;
const labels = computed<Record<string, string>>(() => ({
  pending: t("human.grantStates.pending"),
  expired: t("human.grantStates.expired"),
  redeemed: t("human.grantStates.redeemed"),
  revoked: t("human.grantStates.revoked"),
}));
const root = "/api/admin/human";
const date = (value: string) => {
  const parsed = new Date(value);
  return Number.isNaN(parsed.getTime()) ? "—" : formatApiDate(value);
};
function parseRequiredIso(value: string): string {
  if (!value) throw new Error(t("human.errors.expiryRequired"));
  const parsed = new Date(value);
  if (Number.isNaN(parsed.getTime())) {
    throw new Error(t("human.errors.expiryInvalid"));
  }
  return parsed.toISOString();
}
function local(value: string) {
  const d = new Date(value);
  if (Number.isNaN(d.getTime())) return "";
  return new Date(d.getTime() - d.getTimezoneOffset() * 60000)
    .toISOString()
    .slice(0, 19);
}
async function reload() {
  if (state.demoMode) {
    grants.value = [];
    devices.value = [];
    now.value = Date.now();
    return;
  }
  const [g, d] = await Promise.all([
    apiFetch(root + "/setups"),
    apiFetch(root + "/clients"),
  ]);
  grants.value = g;
  devices.value = d;
  now.value = Date.now();
}
async function run(action: () => Promise<void>) {
  if (busy.value) return;
  busy.value = true;
  error.value = "";
  try {
    await action();
  } catch (e) {
    error.value =
      e instanceof Error ? e.message : t("common.requestFailedRetry");
  } finally {
    busy.value = false;
  }
}
function request(path: string, method: string, data?: object) {
  return apiFetch(root + path, {
    method,
    ...(data
      ? {
          headers: { "Content-Type": "application/json" },
          body: JSON.stringify(data),
        }
      : {}),
  });
}
async function issue() {
  await run(async () => {
    result.value = "";
    const generation = ++secretGeneration;
    const response = await request("/setups", "POST", {
      client_name: name.value.trim(),
      expires_in_hours: hours.value,
      device_until: forever.value ? null : parseRequiredIso(until.value),
    });
    if (generation === secretGeneration) result.value = response.setup_code;
    await reload();
  });
}
function edit(device: Device) {
  editId.value = device.installation_id;
  editForever.value = !device.device_until;
  editUntil.value = device.device_until ? local(device.device_until) : "";
}
async function save() {
  await run(async () => {
    await request(
      "/clients/" + encodeURIComponent(editId.value) + "/expiry",
      "PUT",
      {
        device_until: editForever.value
          ? null
          : parseRequiredIso(editUntil.value),
      },
    );
    editId.value = "";
    await reload();
  });
}
async function revoke(path: string, message: string) {
  if (!window.confirm(message)) return;
  await run(async () => {
    await request(path + "/revoke", "POST");
    result.value = "";
    editId.value = "";
    await reload();
  });
}
function clearSecret() {
  secretGeneration++;
  result.value = "";
}
onMounted(() => {
  void run(reload);
  timer = window.setInterval(() => {
    now.value = Date.now();
  }, 1000);
  window.addEventListener("pagehide", clearSecret);
});
onBeforeUnmount(() => {
  clearSecret();
  clearInterval(timer);
  window.removeEventListener("pagehide", clearSecret);
});
</script>
<template>
  <div
    class="content-container mcp-onboarding human-access table-page-viewport"
  >
    <header class="page-header">
      <div>
        <h1 class="page-title" tabindex="-1">{{ t("human.title") }}</h1>
        <p class="page-desc">{{ t("human.desc") }}</p>
      </div>
      <div class="page-header-actions">
        <button
          class="btn btn-secondary btn-sm"
          :disabled="busy"
          @click="run(reload)"
        >
          <RefreshCw :size="14" aria-hidden="true" />
          <span>{{ t("human.refreshBtn") }}</span>
        </button>
        <button
          class="btn btn-primary btn-sm"
          :disabled="busy"
          @click="
            error = '';
            issuing = true;
          "
        >
          <KeyRound :size="15" aria-hidden="true" />
          <span>{{ t("human.issueBtn") }}</span>
        </button>
      </div>
    </header>

    <p v-if="error && !issuing && !editId" class="mcp-error" role="alert">
      {{ error }}
    </p>

    <div class="filter-toolbar tools-toolbar compact-toolbar">
      <div class="input-group toolbar-search">
        <label class="sr-only" for="human-search">{{
          t("human.searchLabel")
        }}</label>
        <input
          id="human-search"
          v-model="keyword"
          class="input"
          type="search"
          :placeholder="t('human.searchPlaceholder')"
        />
      </div>
      <div class="input-group toolbar-select">
        <label class="sr-only" for="human-status-filter">{{
          t("human.statusFilterLabel")
        }}</label>
        <select id="human-status-filter" v-model="statusFilter" class="select">
          <option value="all">{{ t("common.allStatuses") }}</option>
          <option value="active">{{ t("human.filterActive") }}</option>
          <option value="pending">{{ t("human.filterPending") }}</option>
          <option value="expired">{{ t("human.filterExpired") }}</option>
          <option value="revoked">{{ t("human.filterRevoked") }}</option>
        </select>
      </div>
      <button
        v-if="keyword || statusFilter !== 'all'"
        type="button"
        class="btn btn-ghost btn-sm"
        @click="
          keyword = '';
          statusFilter = 'all';
        "
      >
        {{ t("common.reset") }}
      </button>
    </div>

    <section
      class="table-container table-card"
      :aria-label="t('human.tableAriaLabel')"
    >
      <div v-if="pagedRows.length" class="table-wrapper">
        <table class="ops-table">
          <thead>
            <tr>
              <th scope="col">{{ t("human.colDeviceName") }}</th>
              <th scope="col">{{ t("human.colGrantCode") }}</th>
              <th scope="col">{{ t("human.colDeviceTerm") }}</th>
              <th scope="col">{{ t("human.colLastSeen") }}</th>
              <th scope="col">{{ t("common.actions") }}</th>
            </tr>
          </thead>
          <tbody>
            <tr
              v-for="{ grant, device } in pagedRows"
              :key="grant?.grant_id || device!.installation_id"
            >
              <td :data-label="t('human.colDeviceName')">
                <strong class="table-primary-text">{{
                  device?.client_name ||
                  grant?.client_name ||
                  t("human.unnamedDevice")
                }}</strong>
              </td>
              <td :data-label="t('human.colGrantCode')">
                <span class="badge" :class="rowBadgeClass(grant)">
                  <span class="badge-dot" aria-hidden="true"></span>
                  {{
                    grant
                      ? labels[grantState(grant)] || t("common.unknown")
                      : t("human.registered")
                  }}
                </span>
                <div
                  v-if="grant && grantState(grant) === 'pending'"
                  class="table-secondary-text"
                >
                  {{
                    t("human.importableUntil", { date: date(grant.expires_at) })
                  }}
                </div>
              </td>
              <td :data-label="t('human.colDeviceTerm')">
                <template v-if="device">
                  <span v-if="device.revoked" class="badge badge-danger">{{
                    t("common.status.revoked")
                  }}</span>
                  <template v-else-if="device.device_until">
                    <span
                      v-if="Date.parse(device.device_until) <= now"
                      class="badge badge-degraded"
                      >{{ t("common.status.expired") }}</span
                    >
                    <span class="font-mono">{{
                      date(device.device_until)
                    }}</span>
                  </template>
                  <template v-else>{{ t("human.neverExpires") }}</template>
                </template>
                <template v-else>—</template>
              </td>
              <td :data-label="t('human.colLastSeen')" class="font-mono">
                {{ device?.last_seen ? date(device.last_seen) : "—" }}
              </td>
              <td :data-label="t('common.actions')">
                <div class="action-row">
                  <template v-if="device && !device.revoked">
                    <button
                      class="btn btn-secondary btn-sm"
                      :disabled="busy"
                      @click="
                        error = '';
                        edit(device);
                      "
                    >
                      {{ t("human.editTermBtn") }}
                    </button>
                    <button
                      class="btn btn-secondary btn-sm"
                      :disabled="busy"
                      @click="
                        revoke(
                          '/clients/' +
                            encodeURIComponent(device.installation_id),
                          t('human.revokeDeviceConfirm'),
                        )
                      "
                    >
                      {{ t("human.revokeDeviceBtn") }}
                    </button>
                  </template>
                  <button
                    v-else-if="grant && grantState(grant) === 'pending'"
                    class="btn btn-secondary btn-sm"
                    :disabled="busy"
                    @click="
                      revoke(
                        '/setups/' + encodeURIComponent(grant.grant_id),
                        t('human.voidGrantConfirm'),
                      )
                    "
                  >
                    {{ t("human.voidGrantBtn") }}
                  </button>
                  <span v-else>—</span>
                </div>
              </td>
            </tr>
          </tbody>
        </table>
      </div>
      <EmptyState
        v-else
        :title="
          busy
            ? t('human.emptyLoading')
            : rows.length
              ? t('human.emptyFilteredTitle')
              : t('human.emptyNoneTitle')
        "
        :description="
          rows.length ? t('human.emptyFilteredDesc') : t('human.emptyNoneDesc')
        "
      />
      <footer v-if="filteredRows.length" class="table-pagination">
        <span role="status">
          {{
            t("human.paginationStatus", {
              matched: filteredRows.length,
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
              :aria-label="t('human.pageSizeAriaLabel')"
            >
              <option :value="25">
                {{ t("human.pageSizeUnit", { n: 25 }) }}
              </option>
              <option :value="50">
                {{ t("human.pageSizeUnit", { n: 50 }) }}
              </option>
              <option :value="100">
                {{ t("human.pageSizeUnit", { n: 100 }) }}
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

    <ModalShell
      v-if="issuing"
      :title="t('human.issueModalTitle')"
      :busy="busy"
      @close="closeIssue"
    >
      <div class="modal-body">
        <p v-if="error" class="mcp-error" role="alert">{{ error }}</p>
        <form v-if="!result" class="grant-form" @submit.prevent="issue">
          <div class="input-group">
            <label class="input-label" for="human-device-name">{{
              t("human.deviceNameLabel")
            }}</label>
            <input
              id="human-device-name"
              v-model="name"
              class="input"
              required
              maxlength="80"
              :placeholder="t('human.deviceNamePlaceholder')"
            />
          </div>
          <div class="input-group">
            <label class="input-label" for="human-code-hours">{{
              t("human.codeExpiryLabel")
            }}</label>
            <select id="human-code-hours" v-model.number="hours" class="select">
              <option :value="1">{{ t("human.expiry1h") }}</option>
              <option :value="24">{{ t("human.expiry24h") }}</option>
              <option :value="168">{{ t("human.expiry7d") }}</option>
            </select>
          </div>
          <fieldset class="device-term">
            <legend class="input-label">
              {{ t("human.deviceTermLegend") }}
            </legend>
            <div class="term-controls">
              <div class="term-options">
                <label>
                  <input
                    v-model="forever"
                    type="radio"
                    name="device-term"
                    :value="false"
                  />
                  {{ t("human.specifyExpiry") }}
                </label>
                <label>
                  <input
                    v-model="forever"
                    type="radio"
                    name="device-term"
                    :value="true"
                  />
                  {{ t("human.neverExpires") }}
                </label>
              </div>
              <input
                v-if="!forever"
                v-model="until"
                class="input term-date"
                type="datetime-local"
                :aria-label="t('human.deviceExpiryAriaLabel')"
                required
              />
            </div>
          </fieldset>
          <button
            class="btn btn-primary issue-button"
            :disabled="busy"
            type="submit"
          >
            <KeyRound :size="16" aria-hidden="true" />{{ t("human.issueBtn") }}
          </button>
        </form>
        <div v-if="result" class="issued">
          <label
            >{{ t("human.issuedCodeLabel")
            }}<textarea :value="result" readonly rows="2" spellcheck="false" />
          </label>
          <div class="actions">
            <button
              class="btn btn-primary"
              @click="copyToClipboard(result, t('human.copyCodeName'))"
            >
              {{ t("human.copyCodeBtn") }}</button
            ><button class="btn btn-secondary" @click="closeIssue">
              {{ t("human.clearCloseBtn") }}
            </button>
          </div>
        </div>
      </div>
    </ModalShell>

    <ModalShell
      v-if="editId"
      :title="
        t('human.editModalTitle', {
          name:
            devices.find((d) => d.installation_id === editId)?.client_name ||
            t('human.fallbackClientName'),
        })
      "
      :busy="busy"
      @close="
        editId = '';
        error = '';
      "
    >
      <form class="edit modal-body" @submit.prevent="save">
        <p v-if="error" class="mcp-error" role="alert">{{ error }}</p>
        <label
          >{{ t("human.deviceValidUntilLabel")
          }}<input
            type="datetime-local"
            step="1"
            v-model="editUntil"
            :required="!editForever"
            :disabled="editForever"
        /></label>
        <label class="check"
          ><input type="checkbox" v-model="editForever" />{{
            t("human.neverExpires")
          }}</label
        >
        <button class="btn btn-primary" :disabled="busy">
          {{ t("human.saveTermBtn") }}
        </button>
      </form>
    </ModalShell>
  </div>
</template>
<style scoped>
.human-access {
  container-type: inline-size;
}
.edit,
.actions {
  display: flex;
  align-items: center;
  gap: 12px;
  flex-wrap: wrap;
}
.edit label,
.issued label {
  display: grid;
  gap: 7px;
  font-weight: 550;
}
label.check {
  display: flex;
  align-items: center;
  align-self: center;
}
.edit input:not([type="checkbox"]),
.issued textarea {
  font: inherit;
  color: inherit;
  background: var(--bg-input);
  border: 1px solid var(--border-default);
  border-radius: 6px;
  padding: 8px;
  min-width: 0;
  max-width: 100%;
}
.table-card {
  min-width: 0;
}
.ops-table th,
.ops-table td {
  text-align: start;
}
.ops-table td:first-child {
  overflow-wrap: anywhere;
}
.modal-body {
  padding: 16px 24px 24px;
}
.issued textarea {
  width: 100%;
  min-height: 6rem;
  overflow-wrap: anywhere;
}
@container (max-width: 42rem) {
  .table-wrapper {
    overflow: visible;
  }
  .ops-table,
  .ops-table tbody {
    display: block;
    min-width: 0;
    width: 100%;
  }
  .ops-table thead {
    position: absolute;
    width: 1px;
    height: 1px;
    overflow: hidden;
    clip-path: inset(50%);
  }
  .ops-table tr {
    display: grid;
    gap: 8px 14px;
    grid-template-columns: minmax(0, 1fr) auto;
    padding: 12px 14px;
    border-bottom: 1px solid var(--border-default);
  }
  .ops-table tr:last-child {
    border-bottom: 0;
  }
  .ops-table td {
    padding: 0;
    border: 0;
    white-space: normal;
  }
  .ops-table td:nth-child(n + 3) {
    grid-column: 1 / -1;
  }
  .ops-table td:nth-child(3)::before,
  .ops-table td:nth-child(4)::before {
    content: attr(data-label);
    display: inline-block;
    min-width: 9.5em;
    margin-right: 8px;
    color: var(--text-secondary);
  }
  .ops-table td:last-child {
    padding-top: 4px;
  }
}
.edit,
.issued {
  width: 100%;
  padding-top: 12px;
}
.issued .actions {
  margin-top: 8px;
}
.grant-form {
  display: grid;
  grid-template-columns: minmax(0, 1fr);
  align-items: end;
  gap: 16px;
}
.grant-form .input-group,
.device-term {
  min-width: 0;
}
.device-term {
  margin: 0;
  padding: 0;
  border: 0;
}
.device-term legend {
  padding: 0;
  margin-bottom: 6px;
}
.term-controls,
.term-options {
  display: flex;
  align-items: center;
}
.term-controls {
  flex-wrap: wrap;
  gap: 8px 12px;
}
.term-options {
  min-height: 40px;
  padding: 3px;
  gap: 2px;
  border: 1px solid var(--border-default);
  border-radius: var(--radius-md);
  background: var(--bg-input);
}
.term-options label {
  display: flex;
  justify-content: center;
  align-items: center;
  gap: 6px;
  min-height: 34px;
  padding: 0 10px;
  border-radius: var(--radius-sm);
  color: var(--text-secondary);
  font-size: 13.5px;
  cursor: pointer;
  white-space: nowrap;
}
.term-options label:has(:checked) {
  color: var(--text-primary);
  background: var(--color-brand-subtle);
  box-shadow: inset 0 0 0 1px var(--color-brand-border);
}
.term-options label:has(:focus-visible) {
  outline: 2px solid var(--border-focus);
  outline-offset: 1px;
}
.term-options input {
  width: 14px;
  height: 14px;
  margin: 0;
  accent-color: var(--color-brand);
}
.term-date {
  width: auto;
  min-width: 0;
  max-width: 100%;
}
.issue-button {
  justify-self: end;
}
@container (max-width: 46rem) {
  .issue-button {
    justify-self: stretch;
  }
}
@container (max-width: 30rem) {
  .term-controls {
    align-items: stretch;
    flex-direction: column;
  }
  .term-options label {
    flex: 1;
    min-height: 40px;
  }
}
@media (max-width: 650px) {
  .edit {
    align-items: stretch;
    flex-direction: column;
  }
  .check {
    align-self: start !important;
  }
}
</style>

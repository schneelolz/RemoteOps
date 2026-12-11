<script setup lang="ts">
import { computed, onMounted, onBeforeUnmount, ref } from "vue";
import ModalShell from "../components/ModalShell.vue";
import { KeyRound } from "@lucide/vue";
import { apiFetch, copyToClipboard } from "../services/core";
import { state } from "../services/store";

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
const labels: Record<string, string> = {
  pending: "待导入",
  expired: "已过期",
  redeemed: "已导入",
  revoked: "已撤销",
};
const root = "/api/admin/human";
const date = (value: string) => {
  const parsed = new Date(value);
  return Number.isNaN(parsed.getTime()) ? "—" : parsed.toLocaleString();
};
function parseRequiredIso(value: string): string {
  if (!value) throw new Error("请选择有效的设备使用期限");
  const parsed = new Date(value);
  if (Number.isNaN(parsed.getTime())) {
    throw new Error("设备使用期限格式无效，请重新选择");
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
    error.value = e instanceof Error ? e.message : "请求失败，请重试";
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
    await request("/clients/" + encodeURIComponent(editId.value) + "/expiry", "PUT", {
      device_until: editForever.value ? null : parseRequiredIso(editUntil.value),
    });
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
  <div class="content-container mcp-onboarding human-access">
    <header class="page-header">
      <div>
        <h1 class="page-title" tabindex="-1">人工运维端接入</h1>
        <p class="page-desc">
          工程师在公版运维端导入一次授权串，即可在这台电脑上连接中继。
        </p>
      </div>
      <div class="actions">
        <button class="btn btn-secondary" :disabled="busy" @click="run(reload)">
          刷新授权
        </button>
        <button
          class="btn btn-primary"
          :disabled="busy"
          @click="
            error = '';
            issuing = true;
          "
        >
          <KeyRound :size="16" aria-hidden="true" />生成授权串
        </button>
      </div>
    </header>
    <p v-if="error && !issuing && !editId" class="mcp-error" role="alert">
      {{ error }}
    </p>
    <ModalShell
      v-if="issuing"
      title="生成设备授权串"
      :busy="busy"
      @close="closeIssue"
    >
      <div class="modal-body">
        <p v-if="error" class="mcp-error" role="alert">{{ error }}</p>
        <form v-if="!result" class="grant-form" @submit.prevent="issue">
          <div class="input-group">
            <label class="input-label" for="human-device-name">设备名称</label>
            <input
              id="human-device-name"
              v-model="name"
              class="input"
              required
              maxlength="80"
              placeholder="例如：值班室电脑"
            />
          </div>
          <div class="input-group">
            <label class="input-label" for="human-code-hours"
              >授权串有效期</label
            >
            <select id="human-code-hours" v-model.number="hours" class="select">
              <option :value="1">1 小时</option>
              <option :value="24">24 小时</option>
              <option :value="168">7 天</option>
            </select>
          </div>
          <fieldset class="device-term">
            <legend class="input-label">设备使用期限</legend>
            <div class="term-controls">
              <div class="term-options">
                <label>
                  <input
                    v-model="forever"
                    type="radio"
                    name="device-term"
                    :value="false"
                  />
                  指定到期时间
                </label>
                <label>
                  <input
                    v-model="forever"
                    type="radio"
                    name="device-term"
                    :value="true"
                  />
                  永不过期
                </label>
              </div>
              <input
                v-if="!forever"
                v-model="until"
                class="input term-date"
                type="datetime-local"
                aria-label="设备到期时间"
                required
              />
            </div>
          </fieldset>
          <button
            class="btn btn-primary issue-button"
            :disabled="busy"
            type="submit"
          >
            <KeyRound :size="16" aria-hidden="true" />生成授权串
          </button>
        </form>
        <div v-if="result" class="issued">
          <label
            >本次授权串（仅显示一次）<textarea
              :value="result"
              readonly
              rows="2"
              spellcheck="false"
            />
          </label>
          <div class="actions">
            <button
              class="btn btn-primary"
              @click="copyToClipboard(result, '授权串')"
            >
              复制授权串</button
            ><button class="btn btn-secondary" @click="closeIssue">
              收起并清除
            </button>
          </div>
        </div>
      </div>
    </ModalShell>
    <section class="card table-card" aria-label="人工运维授权">
      <p v-if="!rows.length" role="status">
        {{ busy ? "正在读取…" : "暂无授权记录。" }}
      </p>
      <div v-else class="table-wrapper">
        <table class="ops-table">
          <thead>
            <tr>
              <th scope="col">设备名称</th>
              <th scope="col">授权串</th>
              <th scope="col">设备使用期限</th>
              <th scope="col">最近连接</th>
              <th scope="col">操作</th>
            </tr>
          </thead>
          <tbody>
            <tr
              v-for="{ grant, device } in rows"
              :key="grant?.grant_id || device!.installation_id"
            >
              <td data-label="设备名称">
                <strong>{{
                  device?.client_name || grant?.client_name || "未命名设备"
                }}</strong>
              </td>
              <td data-label="授权串">
                <span class="badge">{{
                  grant ? labels[grantState(grant)] || "未知" : "已登记"
                }}</span>
                <div
                  v-if="grant && grantState(grant) === 'pending'"
                  class="table-secondary-text"
                >
                  可导入至 {{ date(grant.expires_at) }}
                </div>
              </td>
              <td data-label="设备使用期限">
                <template v-if="device">
                  <span v-if="device.revoked" class="badge badge-danger"
                    >已撤销</span
                  >
                  <template v-else-if="device.device_until">
                    <span
                      v-if="Date.parse(device.device_until) <= now"
                      class="badge badge-degraded"
                      >已到期</span
                    >
                    {{ date(device.device_until) }}
                  </template>
                  <template v-else>永不过期</template>
                </template>
                <template v-else>—</template>
              </td>
              <td data-label="最近连接">
                {{ device?.last_seen ? date(device.last_seen) : "—" }}
              </td>
              <td data-label="操作">
                <div class="actions">
                  <template v-if="device && !device.revoked">
                    <button
                      class="btn btn-secondary btn-sm"
                      :disabled="busy"
                      @click="
                        error = '';
                        edit(device);
                      "
                    >
                      修改期限 / 续期
                    </button>
                    <button
                      class="btn btn-secondary btn-sm"
                      :disabled="busy"
                      @click="
                        revoke(
                          '/clients/' + encodeURIComponent(device.installation_id),
                          '撤销后，这台电脑会断开连接，再次使用需要新的授权串。确认撤销？',
                        )
                      "
                    >
                      撤销设备
                    </button>
                  </template>
                  <button
                    v-else-if="grant && grantState(grant) === 'pending'"
                    class="btn btn-secondary btn-sm"
                    :disabled="busy"
                    @click="
                      revoke(
                        '/setups/' + encodeURIComponent(grant.grant_id),
                        '确认作废这条尚未导入的授权串？',
                      )
                    "
                  >
                    作废授权串
                  </button>
                  <span v-else>—</span>
                </div>
              </td>
            </tr>
          </tbody>
        </table>
      </div>
    </section>
    <ModalShell
      v-if="editId"
      :title="
        '修改设备期限 · ' +
        (devices.find((d) => d.installation_id === editId)?.client_name ||
          '运维端')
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
          >设备可使用至<input
            type="datetime-local"
            step="1"
            v-model="editUntil"
            :required="!editForever"
            :disabled="editForever"
        /></label>
        <label class="check"
          ><input type="checkbox" v-model="editForever" />永不过期</label
        >
        <button class="btn btn-primary" :disabled="busy">保存期限</button>
      </form>
    </ModalShell>
  </div>
</template>
<style scoped>
.human-access {
  max-width: 68rem;
  margin-inline: 0;
  container-type: inline-size;
}
.human-access .card {
  padding: clamp(16px, 2vw, 28px);
}
h2 {
  font-size: 1.1rem;
  margin: 0 0 16px;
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
input[type="checkbox"] {
  width: 16px;
  height: 16px;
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
.ops-table .actions {
  gap: 6px;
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
    padding: 14px 0;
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
    min-width: 7em;
    color: var(--text-secondary);
  }
  .ops-table td:last-child {
    padding-top: 4px;
  }
}

p {
  margin: 5px 0;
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
  gap: 18px 24px;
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
  min-height: 44px;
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
  min-height: 36px;
  padding: 0 10px;
  border-radius: var(--radius-sm);
  color: var(--text-secondary);
  font-size: 14px;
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
  .grant-form {
    grid-template-columns: minmax(0, 1fr);
    gap: 16px;
  }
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
    min-height: 44px;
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

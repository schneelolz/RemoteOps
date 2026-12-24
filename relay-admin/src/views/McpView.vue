<script setup lang="ts">
import { computed, ref, watch } from "vue";
import McpDeviceGrants from "../components/McpDeviceGrants.vue";
import { Plus, ShieldAlert, KeyRound, ChevronDown } from "@lucide/vue";
import * as c from "../services/operations";
import EmptyState from "../components/EmptyState.vue";

const setupStateMeta: Record<string, { label: string; cls: string }> = {
  pending: { label: "待兑换", cls: "badge-info" },
  redeemed: { label: "已兑换", cls: "badge-online" },
  expired: { label: "已过期", cls: "badge-degraded" },
  revoked: { label: "已撤销", cls: "badge-danger" },
};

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

const fields = [
  ["relay", "Relay 地址", "host:7443"],
  ["server_name", "TLS 服务名", "证书对应域名"],
  ["enrollment_url", "登记地址", "https://host/api/mcp/enroll"],
] as const;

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
        <h1 class="page-title" tabindex="-1">MCP 客户端接入</h1>
        <p class="page-desc">
          管理已登记独立凭据、签发一次性设置并维护客户端接入地址与证书。
        </p>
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
          <span>新建一次性设置</span>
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
          <span>旧 Token 客户端接入</span>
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
              ? "兼容模式开启"
              : "仅独立凭据"
          }}
        </span>
        <span class="compact-policy-hint">
          关闭后旧共享 Token 连接将断开，独立客户端凭据与人工运维端不受影响。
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
        <span>允许旧 Token 接入</span>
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
            <span>接入配置</span>
          </span>
          <span v-if="c.state.mcp.settingsDirty" class="badge badge-degraded"
            >有未保存修改</span
          >
          <span v-else-if="isSettingsIncomplete" class="badge badge-danger"
            >尚未配置</span
          >
          <div v-if="!isConfigOpen" class="collapsible-summary">
            <span class="summary-chip font-mono">
              Relay: <strong>{{ c.state.mcp.settingsDraft.relay }}</strong>
            </span>
            <span class="summary-chip font-mono">
              TLS: <strong>{{ c.state.mcp.settingsDraft.server_name }}</strong>
            </span>
            <span class="summary-chip">
              CA:
              <strong>{{ hasCustomCa ? "自定义 CA" : "系统信任根" }}</strong>
            </span>
          </div>
        </div>
        <span class="collapsible-toggle-label">
          <span>{{ isConfigOpen ? "收起配置" : "展开配置" }}</span>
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
            <summary>公开 CA 证书（自签名或私有 CA 场景可选）</summary>
            <div class="mcp-ca-grid">
              <div
                v-for="field in [
                  ['relay_ca_pem', 'Relay CA 证书 (PEM)'],
                  ['enrollment_ca_pem', '登记服务 CA 证书 (PEM)'],
                ]"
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
                  placeholder="-----BEGIN CERTIFICATE-----&#10;…&#10;-----END CERTIFICATE-----"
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
                  ? "有未保存的修改，保存后才能生成一次性设置。"
                  : "接入地址与公开证书保存到 Relay，不包含私钥。"
              }}
            </p>
            <button type="submit" class="btn btn-primary btn-sm">
              {{ c.state.mcp.saving ? "正在保存…" : "保存接入配置" }}
            </button>
          </div>
        </fieldset>
      </form>
    </section>

    <section class="table-container" aria-labelledby="mcp-clients-title">
      <div class="console-tabs-bar">
        <div class="console-tabs" role="tablist" aria-label="MCP 记录视图">
          <button
            id="mcp-clients-title"
            type="button"
            role="tab"
            class="console-tab"
            :class="{ active: activeTab === 'clients' }"
            :aria-selected="activeTab === 'clients'"
            @click="activeTab = 'clients'"
          >
            <span>已登记客户端</span>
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
            <span>一次性设置记录</span>
            <span class="console-tab-count">{{
              c.state.mcp.setups.length
            }}</span>
          </button>
        </div>

        <div class="console-tab-filters">
          <label class="sr-only" for="mcp-table-search">搜索记录</label>
          <input
            id="mcp-table-search"
            v-model="keyword"
            class="input"
            type="search"
            :placeholder="
              activeTab === 'clients'
                ? '搜索客户端名称或安装实例…'
                : '搜索客户端名称、设置 ID 或安装实例…'
            "
          />
          <label class="sr-only" for="mcp-table-status">状态筛选</label>
          <select
            v-if="activeTab === 'clients'"
            id="mcp-table-status"
            v-model="statusFilter"
            class="select"
          >
            <option value="all">全部凭据</option>
            <option value="active">凭据有效</option>
            <option value="tool_admin">含工具管理权</option>
            <option value="revoked">已撤销</option>
          </select>
          <select
            v-else
            id="mcp-table-status"
            v-model="statusFilter"
            class="select"
          >
            <option value="all">全部状态</option>
            <option value="pending">待兑换</option>
            <option value="redeemed">已兑换</option>
            <option value="expired">已过期</option>
            <option value="revoked">已撤销</option>
          </select>
        </div>
      </div>

      <template v-if="activeTab === 'clients'">
        <div v-if="pagedClients.length" class="table-wrapper">
          <table class="ops-table mcp-table mcp-clients-table">
            <thead>
              <tr>
                <th>客户端／安装实例</th>
                <th>凭据状态</th>
                <th>使用与管理权限</th>
                <th>注册时间</th>
                <th>最后在线</th>
                <th>操作</th>
              </tr>
            </thead>
            <tbody>
              <tr v-for="item in pagedClients" :key="item.installation_id">
                <td>
                  <strong class="table-primary-text">{{
                    item.client_name || "未命名客户端"
                  }}</strong>
                  <div class="font-mono table-secondary-text">
                    {{ item.installation_id }}
                  </div>
                </td>
                <td>
                  <span
                    class="badge"
                    :class="item.revoked ? 'badge-danger' : 'badge-online'"
                  >
                    <span class="badge-dot" aria-hidden="true"></span>
                    {{ item.revoked ? "已撤销" : "凭据有效" }}
                  </span>
                </td>
                <td>
                  <div class="table-primary-text">
                    {{
                      item.tool_management ? "普通使用＋工具管理" : "普通使用"
                    }}
                  </div>
                  <label class="tool-permission">
                    <input
                      type="checkbox"
                      role="switch"
                      :aria-label="
                        (item.client_name || '未命名客户端') + '的工具管理权限'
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
                      item.tool_management ? "已授予" : "未授予"
                    }}</span>
                  </label>
                </td>
                <td class="font-mono">
                  {{ c.formatApiDate(item.created_at) }}
                </td>
                <td class="font-mono">
                  {{
                    item.last_seen
                      ? c.formatApiDate(item.last_seen)
                      : "尚未连接"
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
                      修改名称
                    </button>
                    <button
                      class="btn btn-secondary btn-sm"
                      :disabled="item.revoked || c.state.demoMode"
                      @click="selectedInstallation = item.installation_id"
                    >
                      设备授权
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
                      撤销客户端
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
            c.state.mcp.clients.length ? '没有匹配的客户端' : '暂无已登记客户端'
          "
          :description="
            c.state.mcp.clients.length
              ? '尝试清空关键字或切换状态筛选。'
              : '客户端通过一次性设置完成登记后将在此显示。'
          "
        />
      </template>

      <template v-else>
        <div v-if="pagedSetups.length" class="table-wrapper">
          <table class="ops-table mcp-table">
            <thead>
              <tr>
                <th>客户端／设置 ID</th>
                <th>状态</th>
                <th>创建时间</th>
                <th>首次兑换截止</th>
                <th>安装实例</th>
                <th>操作</th>
              </tr>
            </thead>
            <tbody>
              <tr v-for="item in pagedSetups" :key="item.grant_id">
                <td>
                  <strong class="table-primary-text">{{
                    item.client_name || "未命名客户端"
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
                    {{ setupStateMeta[item.state]?.label || "未知" }}
                  </span>
                </td>
                <td class="font-mono">
                  {{ c.formatApiDate(item.created_at) }}
                </td>
                <td class="font-mono">
                  {{ c.formatApiDate(item.expires_at) }}
                </td>
                <td class="font-mono">
                  {{ item.installation_id || "尚未兑换" }}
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
                      修改名称
                    </button>
                    <button
                      class="btn btn-secondary btn-sm"
                      :disabled="
                        item.state === 'revoked' ||
                        c.state.mcp.revoking.has('setups:' + item.grant_id)
                      "
                      @click="c.openMcpRevoke('setups', item.grant_id)"
                    >
                      撤销设置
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
            c.state.mcp.setups.length ? '没有匹配的设置记录' : '暂无一次性设置'
          "
          :description="
            c.state.mcp.setups.length
              ? '尝试清空关键字或切换状态筛选。'
              : '先保存接入配置，再点击右上角“新建一次性设置”生成。'
          "
        />
      </template>

      <footer v-if="activeTotal > 0" class="table-pagination">
        <span role="status">
          {{
            activeTab === "clients"
              ? "工具管理权与现场完全控制独立 · "
              : "有效期仅限制首次兑换，历史代码不再显示 · "
          }}共 <strong>{{ activeTotal }}</strong> 条 · 第 {{ currentPage }} /
          {{ totalPages }} 页
        </span>
        <div class="table-pagination-controls">
          <label class="page-size-label">
            <span>每页</span>
            <select
              v-model.number="pageSize"
              class="select"
              aria-label="每页条数"
            >
              <option :value="25">25 条</option>
              <option :value="50">50 条</option>
              <option :value="100">100 条</option>
            </select>
          </label>
          <button
            type="button"
            class="btn btn-secondary btn-sm"
            :disabled="currentPage <= 1"
            @click="page = Math.max(1, currentPage - 1)"
          >
            上一页
          </button>
          <button
            type="button"
            class="btn btn-secondary btn-sm"
            :disabled="currentPage >= totalPages"
            @click="page = Math.min(totalPages, currentPage + 1)"
          >
            下一页
          </button>
        </div>
      </footer>
    </section>

    <McpDeviceGrants
      v-if="grantClient"
      :key="grantClient.installation_id"
      :installation="grantClient.installation_id"
      :name="grantClient.client_name || '未命名客户端'"
      @close="selectedInstallation = ''"
    />
  </div>
</template>

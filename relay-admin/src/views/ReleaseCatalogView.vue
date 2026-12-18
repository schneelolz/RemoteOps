<script setup lang="ts">
import { computed, onBeforeUnmount, onMounted, ref, watch } from "vue";
import { Plus, RefreshCw, Save, Trash2 } from "@lucide/vue";
import { apiFetch } from "../services/core.js";
import { state } from "../services/store.js";

interface ReleaseRow {
  product: string;
  os: string;
  arch: string;
  version: string;
}

const OS_OPTIONS = ["windows", "linux", "macos"] as const;
const ARCH_OPTIONS = ["x86_64", "aarch64"] as const;
const PRESETS: ReadonlyArray<ReleaseRow> = [
  {
    product: "remoteops-agent",
    os: "windows",
    arch: "x86_64",
    version: "0.2.0-preview.45",
  },
  {
    product: "remoteops-mcp",
    os: "windows",
    arch: "x86_64",
    version: "0.2.0-preview.40",
  },
  {
    product: "remoteops-human-desktop",
    os: "windows",
    arch: "x86_64",
    version: "0.1.0-preview.22",
  },
];

const rows = ref<ReleaseRow[]>([]);
const savedSnapshot = ref("[]");
const updatedAt = ref<string | null>(null);
const persisted = ref(false);
const loading = ref(false);
const saving = ref(false);
const loaded = ref(false);
const error = ref("");
const saved = ref(false);

const normalizedJson = computed(() =>
  JSON.stringify(
    rows.value.map((item) => ({
      product: item.product.trim(),
      os: item.os.trim(),
      arch: item.arch.trim(),
      version: item.version.trim(),
    })),
  ),
);

const isDirty = computed(
  () => loaded.value && normalizedJson.value !== savedSnapshot.value,
);

watch(isDirty, (dirty) => {
  if (dirty) state.unsavedViews.add("release-catalog");
  else state.unsavedViews.delete("release-catalog");
});

onBeforeUnmount(() => {
  state.unsavedViews.delete("release-catalog");
});

function addRow(preset?: ReleaseRow) {
  saved.value = false;
  rows.value.push(
    preset
      ? { ...preset }
      : { product: "", os: "windows", arch: "x86_64", version: "" },
  );
}

function removeRow(index: number) {
  saved.value = false;
  rows.value.splice(index, 1);
}

async function load() {
  loading.value = true;
  error.value = "";
  saved.value = false;
  try {
    const data = await apiFetch("/api/admin/release-catalog");
    const list: ReleaseRow[] = Array.isArray(data?.releases)
      ? data.releases.map((entry: Partial<ReleaseRow>) => ({
          product: String(entry?.product || ""),
          os: String(entry?.os || "windows"),
          arch: String(entry?.arch || "x86_64"),
          version: String(entry?.version || ""),
        }))
      : [];
    rows.value = list;
    savedSnapshot.value = JSON.stringify(list);
    persisted.value = Boolean(data?.persisted);
    updatedAt.value = data?.updated_at || null;
    loaded.value = true;
  } catch (cause) {
    error.value = cause instanceof Error ? cause.message : "版本目录读取失败";
  } finally {
    loading.value = false;
  }
}

async function save() {
  if (saving.value) return;
  error.value = "";
  saved.value = false;
  const cleaned = rows.value.map((item) => ({
    product: item.product.trim(),
    os: item.os.trim(),
    arch: item.arch.trim(),
    version: item.version.trim(),
  }));
  const seen = new Set<string>();
  for (let i = 0; i < cleaned.length; i += 1) {
    const item = cleaned[i];
    if (!item.product || !item.os || !item.arch || !item.version) {
      error.value = `第 ${i + 1} 行存在空字段，请填写完整产品标识、平台和 SemVer 版本号。`;
      return;
    }
    const key = `${item.product}|${item.os}|${item.arch}`;
    if (seen.has(key)) {
      error.value = `存在重复条目：${item.product} (${item.os}/${item.arch})，同一产品与平台只能保留一条。`;
      return;
    }
    seen.add(key);
  }
  saving.value = true;
  try {
    const data = await apiFetch("/api/admin/release-catalog", {
      method: "PUT",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ releases: cleaned }),
    });
    const list: ReleaseRow[] = Array.isArray(data?.releases)
      ? data.releases.map((entry: Partial<ReleaseRow>) => ({
          product: String(entry?.product || ""),
          os: String(entry?.os || "windows"),
          arch: String(entry?.arch || "x86_64"),
          version: String(entry?.version || ""),
        }))
      : cleaned;
    rows.value = list;
    savedSnapshot.value = JSON.stringify(list);
    persisted.value = Boolean(data?.persisted);
    updatedAt.value = data?.updated_at || null;
    saved.value = true;
  } catch (cause) {
    error.value = cause instanceof Error ? cause.message : "版本目录保存失败";
  } finally {
    saving.value = false;
  }
}

onMounted(load);
</script>

<template>
  <div class="content-container">
    <header class="page-header">
      <div>
        <h1 class="page-title" tabindex="-1">客户端版本公告</h1>
        <p class="page-desc">
          维护各产品及平台的最新正式 SemVer 版本；Agent、MCP
          与人工运维端连接 Relay 握手时会自动比对并提示升级，保存后立即热生效，无需重启
          Relay。
        </p>
      </div>
      <div class="page-header-actions">
        <span v-if="isDirty" class="badge badge-degraded">有未保存修改</span>
        <button
          class="btn btn-secondary btn-sm"
          :disabled="loading"
          @click="load"
        >
          <RefreshCw :size="14" aria-hidden="true" />
          <span>{{ loading ? "读取中…" : "重新读取" }}</span>
        </button>
      </div>
    </header>

    <form class="card guide-form" @submit.prevent="save">
      <div class="card-header-row">
        <div class="guide-meta">
          <span class="tag">共 {{ rows.length }} 条记录</span>
          <span class="tag">{{
            persisted ? "已绑定 release-catalog.json" : "仅内存模式"
          }}</span>
          <span v-if="updatedAt" class="table-secondary-text">
            上次更新：{{ new Date(updatedAt).toLocaleString("zh-CN") }}
          </span>
        </div>
        <div class="page-header-actions">
          <button
            v-for="preset in PRESETS"
            :key="preset.product"
            type="button"
            class="btn btn-ghost btn-sm"
            @click="addRow(preset)"
          >
            + {{ preset.product }}
          </button>
          <button
            type="button"
            class="btn btn-secondary btn-sm"
            @click="addRow()"
          >
            <Plus :size="14" aria-hidden="true" />
            <span>新增一行</span>
          </button>
        </div>
      </div>

      <div v-if="rows.length === 0" class="empty-inline">
        当前尚未配置版本公告条目。点击右上角“新增一行”或快速模板添加产品版本。
      </div>

      <div v-else class="table-wrap">
        <table class="data-table">
          <thead>
            <tr>
              <th>产品标识（product）</th>
              <th style="width: 140px">系统（os）</th>
              <th style="width: 140px">架构（arch）</th>
              <th style="width: 220px">最新版本号（SemVer）</th>
              <th style="width: 72px">操作</th>
            </tr>
          </thead>
          <tbody>
            <tr v-for="(row, index) in rows" :key="index">
              <td>
                <input
                  v-model="row.product"
                  type="text"
                  class="input font-mono"
                  placeholder="如 remoteops-mcp / jlai-mcp"
                  aria-label="产品标识"
                />
              </td>
              <td>
                <select v-model="row.os" class="select" aria-label="系统">
                  <option v-for="os in OS_OPTIONS" :key="os" :value="os">
                    {{ os }}
                  </option>
                </select>
              </td>
              <td>
                <select v-model="row.arch" class="select" aria-label="架构">
                  <option
                    v-for="arch in ARCH_OPTIONS"
                    :key="arch"
                    :value="arch"
                  >
                    {{ arch }}
                  </option>
                </select>
              </td>
              <td>
                <input
                  v-model="row.version"
                  type="text"
                  class="input font-mono"
                  placeholder="如 0.2.0-preview.45"
                  aria-label="最新版本号"
                />
              </td>
              <td>
                <button
                  type="button"
                  class="btn btn-ghost btn-sm"
                  title="删除该行"
                  @click="removeRow(index)"
                >
                  <Trash2 :size="14" aria-hidden="true" />
                </button>
              </td>
            </tr>
          </tbody>
        </table>
      </div>

      <p v-if="error" class="mcp-error" role="alert">{{ error }}</p>
      <p v-if="saved" class="status-success" role="status">
        已保存并写入 release-catalog.json，新连接的 Agent、MCP
        和运维端将立即收到最新版本公告。
      </p>

      <div class="mcp-form-actions">
        <span class="mcp-note">
          定制版请填写对应产品标识（如 jlai-desktop-online、jlai-mcp、jlai-human-desktop）。
        </span>
        <button type="submit" class="btn btn-primary btn-sm" :disabled="saving">
          <Save :size="15" aria-hidden="true" />
          <span>{{ saving ? "保存中…" : "保存版本公告" }}</span>
        </button>
      </div>
    </form>
  </div>
</template>

<script setup lang="ts">
import { computed, onBeforeUnmount, onMounted, ref, watch } from "vue";
import { Plus, RefreshCw, Save, Trash2 } from "@lucide/vue";
import { apiFetch, formatApiDate } from "../services/core.js";
import { state } from "../services/store.js";
import { t } from "../i18n";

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
    error.value =
      cause instanceof Error ? cause.message : t("releaseCatalog.loadFailed");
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
      error.value = t("releaseCatalog.rowEmptyError", { row: i + 1 });
      return;
    }
    const key = `${item.product}|${item.os}|${item.arch}`;
    if (seen.has(key)) {
      error.value = t("releaseCatalog.duplicateError", {
        product: item.product,
        os: item.os,
        arch: item.arch,
      });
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
    error.value =
      cause instanceof Error ? cause.message : t("releaseCatalog.saveFailed");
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
        <h1 class="page-title" tabindex="-1">
          {{ t("releaseCatalog.title") }}
        </h1>
        <p class="page-desc">{{ t("releaseCatalog.desc") }}</p>
      </div>
      <div class="page-header-actions">
        <span v-if="isDirty" class="badge badge-degraded">{{
          t("common.unsavedChanges")
        }}</span>
        <button
          class="btn btn-secondary btn-sm"
          :disabled="loading"
          @click="load"
        >
          <RefreshCw :size="14" aria-hidden="true" />
          <span>{{ loading ? t("common.loading") : t("common.reload") }}</span>
        </button>
      </div>
    </header>

    <form class="card guide-form" @submit.prevent="save">
      <div class="card-header-row">
        <div class="guide-meta">
          <span class="tag">{{
            t("releaseCatalog.countTag", { count: rows.length })
          }}</span>
          <span class="tag">{{
            persisted
              ? t("releaseCatalog.persistedTag")
              : t("releaseCatalog.memoryOnlyTag")
          }}</span>
          <span v-if="updatedAt" class="table-secondary-text">
            {{
              t("releaseCatalog.lastUpdated", {
                date: formatApiDate(updatedAt),
              })
            }}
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
            <span>{{ t("releaseCatalog.addRowBtn") }}</span>
          </button>
        </div>
      </div>

      <div v-if="rows.length === 0" class="empty-inline">
        {{ t("releaseCatalog.emptyInline") }}
      </div>

      <div v-else class="table-wrap">
        <table class="data-table">
          <thead>
            <tr>
              <th>{{ t("releaseCatalog.colProduct") }}</th>
              <th style="width: 140px">{{ t("releaseCatalog.colOs") }}</th>
              <th style="width: 140px">{{ t("releaseCatalog.colArch") }}</th>
              <th style="width: 220px">{{ t("releaseCatalog.colVersion") }}</th>
              <th style="width: 72px">{{ t("common.actions") }}</th>
            </tr>
          </thead>
          <tbody>
            <tr v-for="(row, index) in rows" :key="index">
              <td>
                <input
                  v-model="row.product"
                  type="text"
                  class="input font-mono"
                  :placeholder="t('releaseCatalog.productPlaceholder')"
                  :aria-label="t('releaseCatalog.productAriaLabel')"
                />
              </td>
              <td>
                <select
                  v-model="row.os"
                  class="select"
                  :aria-label="t('releaseCatalog.osAriaLabel')"
                >
                  <option v-for="os in OS_OPTIONS" :key="os" :value="os">
                    {{ os }}
                  </option>
                </select>
              </td>
              <td>
                <select
                  v-model="row.arch"
                  class="select"
                  :aria-label="t('releaseCatalog.archAriaLabel')"
                >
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
                  :placeholder="t('releaseCatalog.versionPlaceholder')"
                  :aria-label="t('releaseCatalog.versionAriaLabel')"
                />
              </td>
              <td>
                <button
                  type="button"
                  class="btn btn-ghost btn-sm"
                  :title="t('releaseCatalog.deleteRowTitle')"
                  :aria-label="t('releaseCatalog.deleteRowTitle')"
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
        {{ t("releaseCatalog.savedNotice") }}
      </p>

      <div class="mcp-form-actions">
        <span class="mcp-note">{{
          t("releaseCatalog.customEditionNote")
        }}</span>
        <button type="submit" class="btn btn-primary btn-sm" :disabled="saving">
          <Save :size="15" aria-hidden="true" />
          <span>{{
            saving ? t("common.savingShort") : t("releaseCatalog.saveBtn")
          }}</span>
        </button>
      </div>
    </form>
  </div>
</template>

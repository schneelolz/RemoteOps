<script setup lang="ts">
import { computed, onBeforeUnmount, onMounted, ref, watch } from "vue";
import { RefreshCw, Save } from "@lucide/vue";
import { apiFetch, formatApiDate } from "../services/core.js";
import { state } from "../services/store.js";
import { t } from "../i18n";

const MAX_BYTES = 32768;
const markdown = ref("");
const savedMarkdown = ref("");
const revision = ref(0);
const updatedAt = ref<string | null>(null);
const loading = ref(false);
const saving = ref(false);
const loaded = ref(false);
const error = ref("");
const saved = ref(false);

const isDirty = computed(
  () => loaded.value && markdown.value !== savedMarkdown.value,
);

watch(isDirty, (dirty) => {
  if (dirty) state.unsavedViews.add("global-guide");
  else state.unsavedViews.delete("global-guide");
});

onBeforeUnmount(() => {
  state.unsavedViews.delete("global-guide");
});

function byteLength(value: string) {
  return new globalThis.TextEncoder().encode(value).length;
}

const usedBytes = computed(() => byteLength(markdown.value));
const usedPercent = computed(() =>
  Math.min(100, Math.round((usedBytes.value / MAX_BYTES) * 100)),
);

async function load() {
  loading.value = true;
  error.value = "";
  try {
    const data = await apiFetch("/api/admin/global-guide");
    markdown.value = String(data?.markdown || "");
    savedMarkdown.value = markdown.value;
    revision.value = Number(data?.revision || 0);
    updatedAt.value = data?.updated_at || null;
    loaded.value = true;
  } catch (cause) {
    error.value =
      cause instanceof Error ? cause.message : t("globalGuide.loadFailed");
  } finally {
    loading.value = false;
  }
}

async function save() {
  if (saving.value) return;
  saving.value = true;
  error.value = "";
  saved.value = false;
  try {
    const data = await apiFetch("/api/admin/global-guide", {
      method: "PUT",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({
        markdown: markdown.value,
        expected_revision: revision.value,
      }),
    });
    revision.value = Number(data?.revision || 0);
    updatedAt.value = data?.updated_at || null;
    savedMarkdown.value = markdown.value;
    saved.value = true;
  } catch (cause) {
    error.value =
      cause instanceof Error ? cause.message : t("globalGuide.saveFailed");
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
        <h1 class="page-title" tabindex="-1">{{ t("globalGuide.title") }}</h1>
        <p class="page-desc">{{ t("globalGuide.desc") }}</p>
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
            t("globalGuide.revisionTag", { revision })
          }}</span>
          <span v-if="updatedAt" class="table-secondary-text">
            {{
              t("globalGuide.lastUpdated", { date: formatApiDate(updatedAt) })
            }}
          </span>
        </div>
        <span class="table-secondary-text font-mono">
          {{
            t("globalGuide.bytesCounter", {
              used: usedBytes.toLocaleString(),
              max: MAX_BYTES.toLocaleString(),
              percent: usedPercent,
            })
          }}
        </span>
      </div>

      <div class="byte-meter" aria-hidden="true">
        <div
          class="byte-meter-fill"
          :class="{ 'byte-meter-warn': usedPercent >= 85 }"
          :style="{ width: usedPercent + '%' }"
        ></div>
      </div>

      <div class="input-group">
        <label for="global-guide-markdown" class="input-label">{{
          t("globalGuide.editorLabel")
        }}</label>
        <textarea
          id="global-guide-markdown"
          v-model="markdown"
          class="input font-mono guide-editor"
          rows="18"
          maxlength="32768"
          :placeholder="t('globalGuide.editorPlaceholder')"
          :aria-label="t('globalGuide.editorAriaLabel')"
        />
      </div>

      <p v-if="error" class="mcp-error" role="alert">{{ error }}</p>
      <p v-if="saved" class="status-success" role="status">
        {{ t("globalGuide.savedNotice") }}
      </p>

      <div class="mcp-form-actions">
        <span class="mcp-note">{{ t("globalGuide.revisionNote") }}</span>
        <button type="submit" class="btn btn-primary btn-sm" :disabled="saving">
          <Save :size="15" aria-hidden="true" />
          <span>{{
            saving ? t("common.savingShort") : t("globalGuide.saveBtn")
          }}</span>
        </button>
      </div>
    </form>
  </div>
</template>

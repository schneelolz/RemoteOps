<script setup lang="ts">
import { computed, onBeforeUnmount, onMounted, ref, watch } from "vue";
import {
  Plus,
  Trash2,
  RefreshCw,
  Save,
  ChevronDown,
  MessageSquare,
} from "@lucide/vue";
import { apiFetch, formatApiDate, randomUuid } from "../services/core.js";
import { state } from "../services/store.js";
import { t } from "../i18n";

interface Rule {
  id: string;
  host: string;
  port: number;
  agent_id: string | null;
  installation_id: string | null;
  purpose: string;
  expires_at: string | null;
}

const revision = ref(0);
const rules = ref<Rule[]>([]);
const contact = ref("");
const updatedAt = ref<string | null>(null);
const loading = ref(false);
const saving = ref(false);
const loaded = ref(false);
const error = ref("");
const message = ref("");
const contactExpanded = ref(false);
const savedFingerprint = ref("");

function snapshotFingerprint() {
  return JSON.stringify({ contact: contact.value, rules: rules.value });
}

const isDirty = computed(
  () => loaded.value && snapshotFingerprint() !== savedFingerprint.value,
);

const isContactOpen = computed(
  () => contactExpanded.value || !contact.value.trim(),
);

watch(isDirty, (dirty) => {
  if (dirty) state.unsavedViews.add("tcp-forward");
  else state.unsavedViews.delete("tcp-forward");
});

onBeforeUnmount(() => {
  state.unsavedViews.delete("tcp-forward");
});

async function load() {
  if (loading.value || saving.value) return;
  loading.value = true;
  error.value = "";
  try {
    const data = await apiFetch("/api/admin/tcp-forward-policy");
    rules.value = structuredClone(data.rules);
    contact.value = data.approval_contact;
    revision.value = data.revision;
    updatedAt.value = data.updated_at;
    loaded.value = true;
    savedFingerprint.value = snapshotFingerprint();
  } catch (cause) {
    error.value =
      cause instanceof Error ? cause.message : t("tcpForward.loadFailed");
  } finally {
    loading.value = false;
  }
}

function add() {
  rules.value.push({
    id: randomUuid(),
    host: "",
    port: 80,
    agent_id: null,
    installation_id: null,
    purpose: "",
    expires_at: null,
  });
  message.value = "";
}

function parseIsoDate(value: string): string {
  const date = new Date(value);
  if (Number.isNaN(date.getTime())) {
    throw new Error(t("tcpForward.invalidExpiry"));
  }
  return date.toISOString();
}

async function save() {
  if (!loaded.value || saving.value) return;
  saving.value = true;
  error.value = "";
  message.value = "";
  try {
    const policy = {
      revision: revision.value,
      rules: rules.value.map((rule) => ({
        ...rule,
        host: rule.host.trim(),
        agent_id: rule.agent_id?.trim() || null,
        installation_id: rule.installation_id?.trim() || null,
        purpose: rule.purpose.trim(),
        expires_at: rule.expires_at ? parseIsoDate(rule.expires_at) : null,
      })),
      approval_contact: contact.value,
      updated_at: updatedAt.value,
    };
    const result = await apiFetch("/api/admin/tcp-forward-policy", {
      method: "PUT",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ expected_revision: revision.value, policy }),
    });
    revision.value = result.revision;
    updatedAt.value = result.updated_at;
    rules.value = structuredClone(result.rules);
    savedFingerprint.value = snapshotFingerprint();
    message.value = t("tcpForward.savedNotice");
  } catch (cause) {
    error.value =
      (cause instanceof Error
        ? cause.message
        : t("tcpForward.saveFailedDefault")) + t("tcpForward.saveFailedSuffix");
  } finally {
    saving.value = false;
  }
}

function dateValue(value: string | null) {
  if (!value) return "";
  const date = new Date(value);
  if (Number.isNaN(date.getTime())) return "";
  date.setMinutes(date.getMinutes() - date.getTimezoneOffset());
  return date.toISOString().slice(0, 16);
}

function changeDate(rule: Rule, event: Event) {
  const value = (event.target as HTMLInputElement).value;
  if (!value) {
    rule.expires_at = null;
    return;
  }
  const date = new Date(value);
  rule.expires_at = Number.isNaN(date.getTime()) ? value : date.toISOString();
}

onMounted(load);
</script>

<template>
  <div class="content-container tcp-policy">
    <header class="page-header">
      <div>
        <h1 class="page-title" tabindex="-1">{{ t("tcpForward.title") }}</h1>
        <p class="page-desc">{{ t("tcpForward.desc") }}</p>
      </div>
      <div class="page-header-actions">
        <span v-if="isDirty" class="badge badge-degraded">{{
          t("common.unsavedChanges")
        }}</span>
        <button
          class="btn btn-secondary btn-sm"
          :disabled="loading || saving"
          @click="load"
        >
          <RefreshCw :size="14" aria-hidden="true" />
          <span>{{ loading ? t("common.loading") : t("common.reload") }}</span>
        </button>
      </div>
    </header>

    <p v-if="loading && !loaded" class="mcp-note" role="status">
      {{ t("tcpForward.loadingNote") }}
    </p>

    <form v-if="loaded" class="policy-stack" @submit.prevent="save">
      <section
        class="card collapsible-card"
        :class="{ 'is-open': isContactOpen }"
      >
        <button
          type="button"
          class="collapsible-header"
          :aria-expanded="isContactOpen"
          aria-controls="tcp-contact-panel"
          @click="contactExpanded = !contactExpanded"
        >
          <div class="collapsible-header-main">
            <span class="compact-policy-title">
              <MessageSquare :size="16" aria-hidden="true" />
              <span>{{ t("tcpForward.contactTitle") }}</span>
            </span>
            <span v-if="!isContactOpen" class="summary-chip">
              <strong>{{ contact }}</strong>
            </span>
          </div>
          <span class="collapsible-toggle-label">
            <span>{{
              isContactOpen
                ? t("tcpForward.collapseContact")
                : t("tcpForward.editContact")
            }}</span>
            <ChevronDown
              :size="16"
              class="collapsible-chevron"
              aria-hidden="true"
            />
          </span>
        </button>

        <div
          v-show="isContactOpen"
          id="tcp-contact-panel"
          class="collapsible-body"
        >
          <div class="input-group">
            <label class="sr-only" for="tcp-approval-contact">{{
              t("tcpForward.contactTitle")
            }}</label>
            <textarea
              id="tcp-approval-contact"
              v-model="contact"
              class="input"
              rows="2"
              maxlength="1024"
              :placeholder="t('tcpForward.contactPlaceholder')"
              required
            />
            <p class="policy-help">{{ t("tcpForward.contactHelp") }}</p>
          </div>
        </div>
      </section>

      <section class="card policy-form">
        <div class="card-header-row">
          <div class="policy-meta">
            <h2 class="section-title">{{ t("tcpForward.rulesTitle") }}</h2>
            <span class="tag">{{
              t("tcpForward.revisionTag", { revision })
            }}</span>
            <span v-if="updatedAt"> · {{ formatApiDate(updatedAt) }} </span>
          </div>
          <div class="action-row">
            <span class="badge badge-info">{{
              t("tcpForward.rulesCount", { count: rules.length })
            }}</span>
            <button
              type="button"
              class="btn btn-secondary btn-sm"
              :disabled="saving || rules.length >= 256"
              @click="add"
            >
              <Plus :size="14" aria-hidden="true" />
              <span>{{ t("tcpForward.addRuleBtn") }}</span>
            </button>
          </div>
        </div>

        <div v-if="rules.length === 0" class="policy-empty" role="status">
          {{ t("tcpForward.emptyRules") }}
        </div>

        <fieldset
          v-for="(rule, index) in rules"
          :key="rule.id"
          class="policy-rule"
          :disabled="saving"
        >
          <div class="policy-rule-header">
            <span class="policy-rule-title">
              {{ t("tcpForward.ruleTitle", { index: index + 1 }) }}
              <span v-if="rule.host" class="font-mono policy-rule-endpoint">
                · {{ rule.host }}:{{ rule.port }}
              </span>
            </span>
            <button
              type="button"
              class="btn btn-ghost btn-sm policy-remove-btn"
              @click="rules.splice(index, 1)"
            >
              <Trash2 :size="14" aria-hidden="true" />
              <span>{{ t("common.remove") }}</span>
            </button>
          </div>
          <div class="policy-grid">
            <label class="policy-field">
              <span class="input-label">{{ t("tcpForward.fieldHost") }}</span>
              <input
                v-model="rule.host"
                class="input font-mono"
                required
                maxlength="253"
                :placeholder="t('tcpForward.fieldHostPlaceholder')"
              />
            </label>
            <label class="policy-field">
              <span class="input-label">{{ t("tcpForward.fieldPort") }}</span>
              <input
                v-model.number="rule.port"
                class="input font-mono"
                type="number"
                required
                min="1"
                max="65535"
              />
            </label>
            <label class="policy-field">
              <span class="input-label">{{
                t("tcpForward.fieldPurpose")
              }}</span>
              <input
                v-model="rule.purpose"
                class="input"
                required
                maxlength="1024"
                :placeholder="t('tcpForward.fieldPurposePlaceholder')"
              />
            </label>
            <label class="policy-field">
              <span class="input-label">{{
                t("tcpForward.fieldAgentId")
              }}</span>
              <input
                v-model="rule.agent_id"
                class="input font-mono"
                :placeholder="t('tcpForward.fieldAgentIdPlaceholder')"
              />
            </label>
            <label class="policy-field">
              <span class="input-label">{{
                t("tcpForward.fieldInstallationId")
              }}</span>
              <input
                v-model="rule.installation_id"
                class="input font-mono"
                :placeholder="t('tcpForward.fieldInstallationIdPlaceholder')"
              />
            </label>
            <label class="policy-field">
              <span class="input-label">{{
                t("tcpForward.fieldExpiresAt")
              }}</span>
              <input
                class="input"
                type="datetime-local"
                :value="dateValue(rule.expires_at)"
                @change="changeDate(rule, $event)"
              />
            </label>
          </div>
        </fieldset>

        <div class="policy-footer">
          <p class="policy-help">{{ t("tcpForward.footerHelp") }}</p>
          <button
            type="submit"
            class="btn btn-primary btn-sm"
            :disabled="saving || loading"
          >
            <Save :size="15" aria-hidden="true" />
            <span>{{
              saving ? t("common.savingShort") : t("tcpForward.saveBtn")
            }}</span>
          </button>
        </div>
      </section>
    </form>

    <p v-if="error" class="mcp-error" role="alert">{{ error }}</p>
    <p v-if="message" class="status-success" role="status" aria-live="polite">
      {{ message }}
    </p>
  </div>
</template>

<style scoped>
.policy-stack {
  display: flex;
  flex-direction: column;
  gap: 14px;
}
.policy-form {
  display: grid;
  gap: 12px;
}
.policy-rule {
  min-width: 0;
  padding: 12px 14px;
  border: 1px solid var(--border-default);
  border-radius: var(--radius-md);
  background: var(--bg-card-subtle);
}
.policy-rule-header {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 12px;
  margin-bottom: 10px;
  padding-bottom: 7px;
  border-bottom: 1px solid var(--border-subtle);
}
.policy-rule-title {
  font-size: 13.5px;
  font-weight: 600;
  color: var(--text-primary);
}
.policy-rule-endpoint {
  font-weight: 400;
  color: var(--text-secondary);
}
.policy-remove-btn {
  color: var(--status-danger-text);
}
.policy-grid {
  display: grid;
  grid-template-columns: repeat(3, minmax(0, 1fr));
  gap: 10px 12px;
}
.policy-field {
  display: flex;
  flex-direction: column;
  gap: 4px;
  min-width: 0;
}
.policy-field .input-label {
  font-size: 12px;
}
.policy-field .input {
  padding: 6px 10px;
  font-size: 13px;
  min-height: 34px;
}
.policy-help,
.policy-meta {
  color: var(--text-secondary);
  font-size: 12.5px;
  line-height: 1.5;
  display: flex;
  align-items: center;
  gap: 8px;
  flex-wrap: wrap;
}
.policy-empty {
  padding: 16px;
  border: 1px dashed var(--border-default);
  border-radius: var(--radius-md);
  color: var(--text-secondary);
  background: var(--bg-card-subtle);
  font-size: 13px;
  line-height: 1.6;
}
.policy-footer {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 12px;
  flex-wrap: wrap;
  padding-top: 10px;
  border-top: 1px solid var(--border-subtle);
}
.tcp-policy .input {
  width: 100%;
  min-width: 0;
  box-sizing: border-box;
}
@media (max-width: 1100px) {
  .policy-grid {
    grid-template-columns: repeat(2, minmax(0, 1fr));
  }
}
@media (max-width: 720px) {
  .policy-grid {
    grid-template-columns: minmax(0, 1fr);
  }
  .tcp-policy .page-header {
    align-items: stretch;
    gap: 12px;
    flex-direction: column;
  }
}
</style>

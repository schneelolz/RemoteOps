<script setup lang="ts">
import { ref } from "vue";
import { Eye, EyeOff, ShieldCheck } from "@lucide/vue";
import { changePassword } from "../services/operations";
import { t } from "../i18n";

const current = ref(""),
  password = ref(""),
  confirm = ref(""),
  showCurrent = ref(false),
  showNew = ref(false),
  showConfirm = ref(false),
  busy = ref(false),
  error = ref("");

async function save() {
  if (busy.value) return;
  error.value = "";
  if (password.value !== confirm.value) {
    error.value = t("settings.mismatchError");
    return;
  }
  busy.value = true;
  try {
    await changePassword(current.value, password.value, confirm.value);
    current.value = password.value = confirm.value = "";
    showCurrent.value = showNew.value = showConfirm.value = false;
  } catch {
    error.value = t("settings.saveFailedError");
  } finally {
    busy.value = false;
  }
}
</script>
<template>
  <div class="content-container">
    <header class="page-header">
      <div>
        <h1 class="page-title" tabindex="-1">{{ t("settings.title") }}</h1>
        <p class="page-desc">{{ t("settings.desc") }}</p>
      </div>
    </header>

    <form class="card settings-form" @submit.prevent="save">
      <h2 class="section-title">{{ t("settings.changePasswordTitle") }}</h2>
      <div class="settings-policy">
        <ShieldCheck :size="16" aria-hidden="true" />
        <span>{{ t("settings.policyHint") }}</span>
      </div>

      <div class="input-group">
        <label for="current-admin-password" class="input-label">{{
          t("settings.currentPasswordLabel")
        }}</label>
        <div class="password-input">
          <input
            id="current-admin-password"
            v-model="current"
            class="input"
            :type="showCurrent ? 'text' : 'password'"
            :placeholder="t('settings.currentPasswordPlaceholder')"
            autocomplete="current-password"
            required
          />
          <button
            type="button"
            class="password-toggle-icon"
            :aria-label="
              showCurrent ? t('common.hidePassword') : t('common.showPassword')
            "
            :aria-pressed="showCurrent"
            :title="
              showCurrent ? t('common.hidePassword') : t('common.showPassword')
            "
            @click="showCurrent = !showCurrent"
          >
            <EyeOff v-if="showCurrent" :size="18" aria-hidden="true" />
            <Eye v-else :size="18" aria-hidden="true" />
          </button>
        </div>
      </div>

      <div class="input-group">
        <label for="new-admin-password" class="input-label">{{
          t("settings.newPasswordLabel")
        }}</label>
        <div class="password-input">
          <input
            id="new-admin-password"
            v-model="password"
            class="input"
            :type="showNew ? 'text' : 'password'"
            :placeholder="t('settings.newPasswordPlaceholder')"
            autocomplete="new-password"
            minlength="12"
            required
          />
          <button
            type="button"
            class="password-toggle-icon"
            :aria-label="
              showNew ? t('common.hidePassword') : t('common.showPassword')
            "
            :aria-pressed="showNew"
            :title="
              showNew ? t('common.hidePassword') : t('common.showPassword')
            "
            @click="showNew = !showNew"
          >
            <EyeOff v-if="showNew" :size="18" aria-hidden="true" />
            <Eye v-else :size="18" aria-hidden="true" />
          </button>
        </div>
      </div>

      <div class="input-group">
        <label for="confirm-admin-password" class="input-label">{{
          t("settings.confirmPasswordLabel")
        }}</label>
        <div class="password-input">
          <input
            id="confirm-admin-password"
            v-model="confirm"
            class="input"
            :type="showConfirm ? 'text' : 'password'"
            :placeholder="t('settings.confirmPasswordPlaceholder')"
            autocomplete="new-password"
            required
          />
          <button
            type="button"
            class="password-toggle-icon"
            :aria-label="
              showConfirm ? t('common.hidePassword') : t('common.showPassword')
            "
            :aria-pressed="showConfirm"
            :title="
              showConfirm ? t('common.hidePassword') : t('common.showPassword')
            "
            @click="showConfirm = !showConfirm"
          >
            <EyeOff v-if="showConfirm" :size="18" aria-hidden="true" />
            <Eye v-else :size="18" aria-hidden="true" />
          </button>
        </div>
      </div>

      <p v-if="error" class="mcp-error" role="alert">{{ error }}</p>

      <div class="settings-form-actions">
        <button type="submit" class="btn btn-primary btn-sm" :disabled="busy">
          {{ busy ? t("common.saving") : t("settings.submitBtn") }}
        </button>
      </div>
    </form>
  </div>
</template>

<script setup lang="ts">
import { ref } from "vue";
import { Eye, EyeOff, Lock, ShieldCheck } from "@lucide/vue";
import { login, state, setTheme } from "../services/operations";
import { LOCALE_OPTIONS, locale, setLocale, t } from "../i18n";
import RemoteOpsMark from "../components/RemoteOpsMark.vue";

const username = ref(""),
  password = ref(""),
  visible = ref(false),
  busy = ref(false),
  error = ref("");

async function submit() {
  if (busy.value) return;
  busy.value = true;
  error.value = "";
  try {
    await login(username.value, password.value);
    password.value = "";
  } catch {
    error.value = t("login.errorFailed");
  } finally {
    busy.value = false;
  }
}
</script>
<template>
  <div class="login-screen">
    <div class="login-topbar">
      <div
        class="locale-switch"
        role="group"
        :aria-label="t('locale.switchAriaLabel')"
      >
        <button
          v-for="opt in LOCALE_OPTIONS"
          :key="opt.code"
          type="button"
          class="locale-switch-btn"
          :class="{ active: locale === opt.code }"
          :aria-pressed="locale === opt.code"
          :lang="opt.code"
          @click="setLocale(opt.code)"
        >
          {{ opt.label }}
        </button>
      </div>
      <select
        class="select theme-select"
        :aria-label="t('app.themeAriaLabel')"
        :value="state.theme"
        @change="setTheme(($event.target as HTMLSelectElement).value)"
      >
        <option value="system">{{ t("app.themeSystem") }}</option>
        <option value="light">{{ t("app.themeLight") }}</option>
        <option value="dark">{{ t("app.themeDark") }}</option>
      </select>
    </div>
    <section class="login-card">
      <div class="login-brand">
        <div class="brand-badge brand-badge-mark" aria-hidden="true">
          <RemoteOpsMark :size="68" />
        </div>
        <div>
          <div class="login-kicker">
            REMOTE<span class="brand-title-accent">OPS</span> RELAY
          </div>
          <h1>{{ t("login.heading") }}</h1>
          <p>{{ t("login.subtitle") }}</p>
        </div>
      </div>

      <form class="login-form" @submit.prevent="submit">
        <div class="input-group">
          <label for="login-username" class="input-label">{{
            t("login.usernameLabel")
          }}</label>
          <input
            id="login-username"
            v-model="username"
            class="input"
            :placeholder="t('login.usernamePlaceholder')"
            autocomplete="username"
            required
          />
        </div>
        <div class="input-group">
          <label for="login-password" class="input-label">{{
            t("login.passwordLabel")
          }}</label>
          <div class="password-input">
            <input
              id="login-password"
              v-model="password"
              class="input"
              :type="visible ? 'text' : 'password'"
              :placeholder="t('login.passwordPlaceholder')"
              autocomplete="current-password"
              required
            />
            <button
              type="button"
              class="password-toggle-icon"
              :aria-label="
                visible ? t('common.hidePassword') : t('common.showPassword')
              "
              :aria-pressed="visible"
              :title="
                visible ? t('common.hidePassword') : t('common.showPassword')
              "
              @click="visible = !visible"
            >
              <EyeOff v-if="visible" :size="18" aria-hidden="true" />
              <Eye v-else :size="18" aria-hidden="true" />
            </button>
          </div>
        </div>
        <p v-if="error" role="alert" class="mcp-error">{{ error }}</p>
        <button
          type="submit"
          class="btn btn-primary login-submit-btn"
          :disabled="busy"
        >
          <Lock :size="16" aria-hidden="true" />
          <span>{{ busy ? t("login.verifying") : t("login.submit") }}</span>
        </button>
      </form>

      <div class="login-footer">
        <span class="login-footer-item">
          <ShieldCheck :size="15" aria-hidden="true" />
          <span>{{ t("login.footerNote") }}</span>
        </span>
      </div>
    </section>
  </div>
</template>

<script setup lang="ts">
import { Copy, Fingerprint, KeyRound, ShieldCheck } from "@lucide/vue";
import * as c from "../services/operations";
import { t } from "../i18n";
</script>
<template>
  <div class="content-container">
    <header class="page-header">
      <div>
        <h1 class="page-title" tabindex="-1">{{ t("identity.title") }}</h1>
        <p class="page-desc">{{ t("identity.desc") }}</p>
      </div>
    </header>

    <div class="identity-layout">
      <section class="card identity-card">
        <h2 class="section-title">
          <Fingerprint :size="18" aria-hidden="true" />
          <span>{{ t("identity.ownerTitle") }}</span>
        </h2>
        <p class="section-desc">{{ t("identity.ownerDesc") }}</p>
        <div class="code-box">
          <span class="font-mono text-break">{{
            c.relayInfo.ownerUuid || t("common.notLoaded")
          }}</span>
          <button
            class="btn btn-secondary btn-sm"
            :disabled="!c.relayInfo.ownerUuid"
            @click="c.copyToClipboard(c.relayInfo.ownerUuid, 'Owner UUID')"
          >
            <Copy :size="14" aria-hidden="true" />
            <span>{{ t("common.copy") }}</span>
          </button>
        </div>
        <div class="identity-meta-row">
          <span>{{
            t("identity.instanceAddr", { address: c.relayInfo.address })
          }}</span>
          <span class="font-mono">{{ c.relayInfo.host }}</span>
        </div>
      </section>

      <section class="card identity-card">
        <h2 class="section-title">
          <KeyRound :size="18" aria-hidden="true" />
          <span>{{ t("identity.controllerCredsTitle") }}</span>
        </h2>
        <div class="key-value-list">
          <div class="kv-item">
            <span class="kv-label">{{ t("identity.humanController") }}</span>
            <span
              class="badge"
              :class="
                c.relayInfo.humanTokenConfigured
                  ? 'badge-online'
                  : 'badge-offline'
              "
            >
              <span class="badge-dot" aria-hidden="true"></span>
              {{
                c.relayInfo.humanTokenConfigured
                  ? t("common.configured")
                  : t("common.notConfigured")
              }}
            </span>
          </div>
          <div class="kv-item">
            <span class="kv-label">{{ t("identity.legacyAiToken") }}</span>
            <span
              class="badge"
              :class="
                c.relayInfo.aiTokenConfigured ? 'badge-info' : 'badge-offline'
              "
            >
              {{
                c.relayInfo.aiTokenConfigured
                  ? t("common.configured")
                  : t("common.notConfigured")
              }}
            </span>
          </div>
          <div class="kv-item">
            <span class="kv-label">{{ t("identity.legacyTokenPolicy") }}</span>
            <span
              class="badge"
              :class="
                c.relayInfo.allowLegacyToken === null
                  ? 'badge-offline'
                  : c.relayInfo.allowLegacyToken
                    ? 'badge-degraded'
                    : 'badge-online'
              "
            >
              {{
                c.relayInfo.allowLegacyToken === null
                  ? t("common.notRead")
                  : c.relayInfo.allowLegacyToken
                    ? t("identity.policyAllowed")
                    : t("identity.policyDisabled")
              }}
            </span>
          </div>
          <div class="kv-item">
            <span class="kv-label">{{ t("identity.tokenFingerprint") }}</span>
            <span class="kv-value font-mono">{{
              c.relayInfo.aiTokenFingerprint || t("common.notConfigured")
            }}</span>
          </div>
        </div>
        <div class="token-management-note">
          <ShieldCheck :size="16" aria-hidden="true" />
          <span>{{ t("identity.mcpNote") }}</span>
        </div>
        <div>
          <RouterLink class="btn btn-secondary btn-sm" to="/mcp">{{
            t("identity.manageMcpLink")
          }}</RouterLink>
        </div>
      </section>
    </div>
  </div>
</template>

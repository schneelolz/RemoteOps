<script setup lang="ts">
import { computed, onMounted, ref } from "vue";
import { agents, apiFetch } from "../services/operations";
import { t } from "../i18n";

const props = defineProps<{ installation: string; name: string }>();
const emit = defineEmits<{ close: [] }>();
const dialog = ref<HTMLDialogElement>();
const grants = ref<string[]>([]);
const selected = ref("");
const ready = ref(false);
const busy = ref(false);
const error = ref("");
const available = computed(() =>
  agents.filter((a) => !grants.value.includes(a.id)),
);
const endpoint =
  "/api/admin/mcp/clients/" +
  encodeURIComponent(props.installation) +
  "/device-grants";

async function reload() {
  ready.value = false;
  error.value = "";
  try {
    const result = await apiFetch(endpoint);
    if (!Array.isArray(result?.agent_instance_ids))
      throw new Error(t("mcp.deviceGrants.loadInvalid"));
    grants.value = result.agent_instance_ids;
    ready.value = true;
  } catch (e) {
    error.value =
      e instanceof Error ? e.message : t("mcp.deviceGrants.loadFailed");
  }
}

async function change(device: string, enabled: boolean) {
  if (busy.value || !ready.value || !device) return;
  busy.value = true;
  error.value = "";
  try {
    await apiFetch(endpoint + "/" + encodeURIComponent(device), {
      method: enabled ? "PUT" : "DELETE",
    });
    selected.value = "";
    await reload();
  } catch (e) {
    ready.value = false;
    error.value =
      e instanceof Error ? e.message : t("mcp.deviceGrants.updateFailed");
  } finally {
    busy.value = false;
  }
}

onMounted(() => {
  dialog.value?.showModal();
  void reload();
});
</script>

<template>
  <dialog
    ref="dialog"
    class="card device-grants"
    aria-labelledby="device-grants-title"
    @close="emit('close')"
  >
    <header class="card-header-row">
      <div>
        <h2 id="device-grants-title" class="section-title">
          {{ t("mcp.deviceGrants.title") }}
        </h2>
        <strong>{{ name }}</strong>
        <div class="font-mono table-secondary-text">{{ installation }}</div>
      </div>
      <button class="btn btn-secondary" @click="dialog?.close()">
        {{ t("common.close") }}
      </button>
    </header>
    <p>{{ t("mcp.deviceGrants.desc") }}</p>
    <p v-if="error" role="alert" class="mcp-error">
      {{ error }}
      <button class="btn btn-secondary btn-sm" @click="reload">
        {{ t("common.reload") }}
      </button>
    </p>
    <template v-if="ready">
      <ul v-if="grants.length">
        <li v-for="id in grants" :key="id">
          <div>
            <strong>{{
              agents.find((a) => a.id === id)?.hostname ||
              t("mcp.deviceGrants.fallbackDeviceName")
            }}</strong>
            <div class="font-mono table-secondary-text">{{ id }}</div>
          </div>
          <button
            class="btn btn-secondary btn-sm"
            :disabled="busy"
            @click="change(id, false)"
          >
            {{ t("mcp.deviceGrants.revokeBtn") }}
          </button>
        </li>
      </ul>
      <p v-else>{{ t("mcp.deviceGrants.empty") }}</p>
      <label class="input-group"
        >{{ t("mcp.deviceGrants.addLabel") }}
        <select v-model="selected" class="select" :disabled="busy">
          <option value="">
            {{ t("mcp.deviceGrants.selectPlaceholder") }}
          </option>
          <option v-for="agent in available" :key="agent.id" :value="agent.id">
            {{ agent.hostname }} · {{ agent.id }}
          </option>
        </select>
      </label>
      <button
        class="btn btn-primary"
        :disabled="busy || !selected"
        @click="change(selected, true)"
      >
        {{ t("mcp.deviceGrants.grantBtn") }}
      </button>
    </template>
    <p v-else-if="!error" role="status">
      {{ t("mcp.deviceGrants.loading") }}
    </p>
  </dialog>
</template>

<style scoped>
.device-grants {
  width: min(34rem, calc(100vw - 2rem));
  max-height: 85vh;
  margin: auto;
  overflow-y: auto;
  color: inherit;
}
.device-grants .card-header-row {
  display: grid;
  grid-template-columns: minmax(0, 1fr) auto;
  align-items: start;
}
.device-grants::backdrop {
  background: rgb(0 0 0 / 42%);
}
.device-grants p,
.device-grants label,
.device-grants ul {
  margin-block: 1rem;
}
.device-grants ul {
  padding: 0;
  list-style: none;
}
.device-grants li {
  display: flex;
  align-items: center;
  justify-content: space-between;
  flex-wrap: wrap;
  gap: 0.5rem;
  padding-block: 0.5rem;
}
.device-grants .font-mono {
  overflow-wrap: anywhere;
}
.device-grants select {
  width: 100%;
  min-width: 0;
}
</style>

<script setup lang="ts">
import { computed, nextTick, ref, watch } from "vue";
import * as c from "../services/operations";
import { t } from "../i18n";
import type { ToolVersion } from "../models";
import ModalShell from "./ModalShell.vue";
const tc = c.state.toolCenter,
  kind = computed(() => c.state.activeModal),
  d = computed(() => tc.draft);
const tabs = computed(() => [
  ["basic", t("tools.editor.tabBasic")],
  ["packages", t("tools.editor.tabPackages")],
  ["advanced", t("tools.editor.tabAdvanced")],
]);
const example = ref("none");
const exampleText = computed(() =>
  JSON.stringify(c.browserStartupExample(example.value), null, 2),
);
const versions = computed(() => {
  try {
    const v = JSON.parse(d.value?.versionsText || "[]");
    return Array.isArray(v) ? (v as ToolVersion[]) : null;
  } catch {
    return null;
  }
});
const title = computed(() =>
  kind.value === "toolCenterEdit"
    ? c.state.modalTargetData?.existing
      ? t("tools.editor.editTitle")
      : t("tools.editor.addTitle")
    : kind.value === "toolCenterPackage"
      ? t("tools.editor.importTitle")
      : t("tools.editor.testTitle"),
);
const fields = computed(
  () =>
    [
      ["id", t("tools.editor.fieldId")],
      ["name", t("tools.editor.fieldName")],
      ["purpose", t("tools.editor.fieldPurpose")],
      ["instructions", t("tools.editor.fieldInstructions")],
      ["examplesText", t("tools.editor.fieldExamples")],
      ["dependenciesText", t("tools.editor.fieldDependencies")],
    ] as const,
);
const testFields = computed(
  () =>
    [
      ["os", t("tools.editor.testOs")],
      ["arch", t("tools.editor.testArch")],
      ["environment", t("tools.editor.testEnv")],
      ["result", t("tools.editor.testResult")],
      ["tested_at", t("tools.editor.testTime")],
    ] as const,
);
async function tabKey(event: KeyboardEvent, index: number) {
  const list = tabs.value;
  const n =
    event.key === "ArrowRight"
      ? (index + 1) % 3
      : event.key === "ArrowLeft"
        ? (index + 2) % 3
        : event.key === "Home"
          ? 0
          : event.key === "End"
            ? 2
            : null;
  if (n !== null) {
    event.preventDefault();
    tc.editorTab = list[n][0];
    await nextTick();
    document.getElementById("tool-editor-tab-" + list[n][0])?.focus();
  }
}
watch(
  () => tc.error,
  async (error) => {
    if (error) {
      await nextTick();
      document.getElementById("tool-form-error")?.focus();
    }
  },
);
</script>
<template>
  <ModalShell :title="title" wide :busy="tc.busy" @close="c.closeModal()"
    ><form
      v-if="kind === 'toolCenterEdit' && d"
      novalidate
      @submit="c.saveManagedTool"
    >
      <div
        class="tools-editor-tabs"
        role="tablist"
        :aria-label="t('tools.editor.tabsAriaLabel')"
      >
        <button
          v-for="(tab, i) in tabs"
          :id="'tool-editor-tab-' + tab[0]"
          :key="tab[0]"
          role="tab"
          type="button"
          :aria-selected="tc.editorTab === tab[0]"
          aria-controls="tool-editor-panel"
          :tabindex="tc.editorTab === tab[0] ? 0 : -1"
          :disabled="tc.busy"
          @click="tc.editorTab = tab[0]"
          @keydown="tabKey($event, i)"
        >
          {{ tab[1] }}
        </button>
      </div>
      <div
        id="tool-editor-panel"
        class="modal-body"
        role="tabpanel"
        :aria-labelledby="'tool-editor-tab-' + tc.editorTab"
      >
        <fieldset class="tools-fields" :disabled="tc.busy">
          <div v-if="tc.editorTab === 'basic'" class="tools-form-grid">
            <div
              v-for="(field, i) in fields"
              :key="field[0]"
              class="input-group"
              :class="{ 'tools-wide': i === 2 || i === 3 }"
            >
              <label class="input-label" :for="'tool-' + field[0]">{{
                field[1]
              }}</label
              ><input
                v-if="i < 2"
                :id="'tool-' + field[0]"
                v-model="d[field[0]]"
                class="input"
                :disabled="i === 0 && c.state.modalTargetData?.existing"
                required
              /><textarea
                v-else
                :id="'tool-' + field[0]"
                v-model="d[field[0]]"
                class="input"
                :rows="i === 2 ? 3 : 5"
                :required="i < 4"
                spellcheck="false"
              />
            </div>
          </div>
          <template v-else-if="tc.editorTab === 'packages'"
            ><p class="mcp-note">
              {{ t("tools.editor.packagesImmutableNote") }}
            </p>
            <p v-if="!versions" class="mcp-error">
              {{ t("tools.editor.invalidVersionsJson") }}
            </p>
            <section
              v-for="v in versions"
              :key="v.version"
              class="tools-package-detail"
            >
              <h3>
                {{ t("tools.editor.versionHeading", { version: v.version }) }}
              </h3>
              <dl
                v-for="p in v.packages"
                :key="p.tool?.package?.sha256"
                class="tools-facts"
              >
                <dt>{{ t("tools.editor.factPlatform") }}</dt>
                <dd>
                  {{
                    (p.tool?.platforms || [])
                      .map((x) => x.os + " / " + x.arch)
                      .join(", ")
                  }}
                </dd>
                <dt>{{ t("tools.editor.factInterface") }}</dt>
                <dd>
                  {{ p.tool?.startup?.interface || t("common.unfilled") }}
                </dd>
                <dt>{{ t("tools.editor.factVerification") }}</dt>
                <dd>
                  {{
                    p.file_verified
                      ? t("tools.list.verified")
                      : t("tools.list.pendingVerify")
                  }}
                </dd>
                <dt>{{ t("tools.editor.factSha256") }}</dt>
                <dd class="font-mono">
                  {{ p.tool?.package?.sha256 || t("common.unfilled") }}
                </dd>
                <dt>{{ t("tools.editor.factTestRecords") }}</dt>
                <dd>
                  {{
                    t("tools.editor.testRecordsCount", {
                      count: p.tests?.length || 0,
                    })
                  }}
                </dd>
              </dl>
            </section>
            <button
              type="button"
              class="btn btn-secondary"
              @click="tc.editorTab = 'advanced'"
            >
              {{ t("tools.editor.editAdvancedBtn") }}
            </button></template
          ><template v-else
            ><p class="mcp-note">{{ t("tools.editor.advancedNote") }}</p>
            <label for="tool-versionsText" class="input-label">{{
              t("tools.editor.versionsJsonLabel")
            }}</label
            ><textarea
              id="tool-versionsText"
              v-model="d.versionsText"
              class="input font-mono tools-code"
              rows="18"
              spellcheck="false"
            />
            <details class="tools-definition">
              <summary>{{ t("tools.editor.browserExampleSummary") }}</summary>
              <label class="input-label" for="tool-startup-kind">{{
                t("tools.editor.startupKindLabel")
              }}</label
              ><select id="tool-startup-kind" v-model="example" class="input">
                <option value="none">
                  {{ t("tools.editor.startupGenericMcp") }}
                </option>
                <option value="playwright">
                  {{ t("tools.editor.startupPlaywright") }}
                </option>
                <option value="agent_browser">
                  {{ t("tools.editor.startupAgentBrowserMcp") }}
                </option>
                <option value="agent_browser_cli">
                  {{ t("tools.editor.startupAgentBrowserCli") }}
                </option>
              </select>
              <pre class="tools-prose font-mono">{{ exampleText }}</pre>
            </details></template
          >
        </fieldset>
        <p
          v-if="tc.error"
          id="tool-form-error"
          class="mcp-error"
          role="alert"
          tabindex="-1"
        >
          {{ tc.error }}
        </p>
      </div>
      <footer class="modal-footer">
        <span class="editor-save-note">{{
          t("tools.editor.saveAllTabsNote")
        }}</span
        ><button
          type="button"
          class="btn btn-secondary"
          :disabled="tc.busy"
          @click="c.closeModal()"
        >
          {{ t("common.cancel") }}</button
        ><button type="submit" class="btn btn-primary" :disabled="tc.busy">
          {{ tc.busy ? t("common.saving") : t("tools.editor.saveToolBtn") }}
        </button>
      </footer>
    </form>
    <form
      v-else-if="kind === 'toolCenterPackage' && d"
      @submit="c.importToolPackage"
    >
      <div class="modal-body">
        <fieldset class="tools-fields" :disabled="tc.busy">
          <label for="tool-package-source" class="input-label">{{
            t("tools.editor.packageSourceLabel")
          }}</label
          ><select id="tool-package-source" v-model="d.source" class="input">
            <option value="hosted">{{ t("tools.editor.sourceHosted") }}</option>
            <option value="external">
              {{ t("tools.editor.sourceExternal") }}
            </option>
          </select>
          <div v-if="d.source === 'hosted'" class="input-group">
            <label for="tool-zip" class="input-label">{{
              t("tools.editor.zipFileLabel")
            }}</label
            ><input
              id="tool-zip"
              type="file"
              class="input"
              accept=".zip,application/zip"
              required
            />
          </div>
          <template v-else
            ><label for="tool-url" class="input-label">{{
              t("tools.editor.externalUrlLabel")
            }}</label
            ><input
              id="tool-url"
              v-model="d.url"
              type="url"
              class="input"
              required /><label
              for="tool-expected_sha256"
              class="input-label"
              >{{ t("tools.editor.expectedShaLabel") }}</label
            ><input
              id="tool-expected_sha256"
              v-model="d.expected_sha256"
              class="input font-mono"
          /></template>
        </fieldset>
        <p class="mcp-note">{{ t("tools.editor.packageSecurityNote") }}</p>
        <p v-if="tc.progress" role="status">{{ tc.progress }}</p>
        <div v-if="tc.receipt" class="tools-receipt">
          <strong>{{ t("tools.editor.receiptTitle") }}</strong>
          <p>
            {{
              t("tools.details.bytesUnit", {
                size: tc.receipt.size.toLocaleString(),
              })
            }}
          </p>
          <p class="font-mono text-break">{{ tc.receipt.sha256 }}</p>
          <button
            type="button"
            class="btn btn-secondary"
            @click="
              c.closeModal();
              c.openToolCenterEditor();
            "
          >
            {{ t("tools.editor.usePackageToCreateBtn") }}
          </button>
        </div>
        <p
          v-if="tc.error"
          id="tool-form-error"
          class="mcp-error"
          role="alert"
          tabindex="-1"
        >
          {{ tc.error }}
        </p>
      </div>
      <footer class="modal-footer">
        <button
          type="button"
          class="btn btn-secondary"
          :disabled="tc.busy"
          @click="c.closeModal()"
        >
          {{ t("common.cancel") }}</button
        ><button class="btn btn-primary" :disabled="tc.busy">
          {{
            tc.busy
              ? t("tools.editor.verifyingBtn")
              : t("tools.editor.verifySaveBtn")
          }}
        </button>
      </footer>
    </form>
    <form v-else-if="d" @submit="c.saveToolPlatformTest">
      <div class="modal-body">
        <fieldset class="tools-fields" :disabled="tc.busy">
          <div class="tools-form-grid">
            <div
              v-for="field in testFields"
              :key="field[0]"
              class="input-group"
              :class="{ 'tools-wide': !['os', 'arch'].includes(field[0]) }"
            >
              <label class="input-label" :for="'tool-test-' + field[0]">{{
                field[1]
              }}</label
              ><textarea
                v-if="['environment', 'result'].includes(field[0])"
                :id="'tool-test-' + field[0]"
                v-model="d[field[0]]"
                class="input"
                rows="4"
                required
              /><input
                v-else
                :id="'tool-test-' + field[0]"
                v-model="d[field[0]]"
                class="input"
                required
              />
            </div>
          </div>
          <label class="tool-permission"
            ><input v-model="d.desktop" type="checkbox" />{{
              t("tools.editor.testDesktopLabel")
            }}</label
          ><label for="tool-test-status" class="input-label">{{
            t("tools.editor.testStatusLabel")
          }}</label
          ><select id="tool-test-status" v-model="d.status" class="input">
            <option value="pending">
              {{ t("tools.details.testStatus.pending") }}
            </option>
            <option value="passed">
              {{ t("tools.details.testStatus.passed") }}
            </option>
            <option value="failed">
              {{ t("tools.details.testStatus.failed") }}
            </option>
          </select>
        </fieldset>
        <p class="mcp-note">{{ t("tools.editor.testNote") }}</p>
        <p
          v-if="tc.error"
          id="tool-form-error"
          class="mcp-error"
          role="alert"
          tabindex="-1"
        >
          {{ tc.error }}
        </p>
      </div>
      <footer class="modal-footer">
        <button
          type="button"
          class="btn btn-secondary"
          :disabled="tc.busy"
          @click="c.closeModal()"
        >
          {{ t("common.cancel") }}</button
        ><button class="btn btn-primary" :disabled="tc.busy">
          {{ tc.busy ? t("common.saving") : t("tools.editor.saveTestBtn") }}
        </button>
      </footer>
    </form></ModalShell
  >
</template>

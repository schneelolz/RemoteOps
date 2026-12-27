<script setup lang="ts">
import { computed, nextTick } from "vue";
import * as c from "../services/operations";
import { t } from "../i18n";
import ModalShell from "./ModalShell.vue";
const tc = c.state.toolCenter;
const tool = computed(() =>
  tc.snapshot?.tools.find((item) => item.id === tc.selected),
);
const version = computed(
  () =>
    tool.value?.versions.find((item) => item.version === tc.detailVersion) ||
    tool.value?.versions[0],
);
const tabs = computed(() => [
  ["guide", t("tools.details.tabGuide")],
  ["packages", t("tools.details.tabPackages")],
  ["tests", t("tools.details.tabTests")],
]);
const statusLabels = computed<Record<string, string>>(() => ({
  passed: t("tools.details.testStatus.passed"),
  failed: t("tools.details.testStatus.failed"),
  pending: t("tools.details.testStatus.pending"),
  unsupported: t("tools.details.testStatus.unsupported"),
}));
async function tabKey(event: KeyboardEvent, index: number) {
  const list = tabs.value;
  const next =
    event.key === "ArrowRight"
      ? (index + 1) % list.length
      : event.key === "ArrowLeft"
        ? (index + list.length - 1) % list.length
        : event.key === "Home"
          ? 0
          : event.key === "End"
            ? list.length - 1
            : null;
  if (next === null) return;
  event.preventDefault();
  tc.detailTab = list[next][0];
  await nextTick();
  document.getElementById("tool-detail-tab-" + tc.detailTab)?.focus();
}
</script>
<template>
  <ModalShell
    :title="tool?.name || t('tools.details.defaultTitle')"
    wide
    @close="c.closeModal()"
  >
    <template v-if="tool">
      <div class="tool-details-subtitle">
        <span class="font-mono">{{ tool.id }}</span
        ><span
          class="badge"
          :class="tool.enabled ? 'badge-online' : 'badge-info'"
          >{{
            tool.enabled
              ? t("common.status.enabled")
              : t("common.status.disabled")
          }}</span
        >
      </div>
      <div
        class="tools-editor-tabs"
        role="tablist"
        :aria-label="t('tools.details.tabsAriaLabel')"
      >
        <button
          v-for="(tab, index) in tabs"
          :id="'tool-detail-tab-' + tab[0]"
          :key="tab[0]"
          type="button"
          role="tab"
          :aria-selected="tc.detailTab === tab[0]"
          aria-controls="tool-detail-panel"
          :tabindex="tc.detailTab === tab[0] ? 0 : -1"
          @click="tc.detailTab = tab[0]"
          @keydown="tabKey($event, index)"
        >
          {{ tab[1] }}
        </button>
      </div>
      <div v-if="tc.detailTab !== 'guide'" class="tool-details-version">
        <label for="tool-detail-version" class="input-label">{{
          t("tools.details.versionLabel")
        }}</label
        ><select
          id="tool-detail-version"
          v-model="tc.detailVersion"
          class="input"
        >
          <option
            v-for="item in tool.versions"
            :key="item.version"
            :value="item.version"
          >
            {{ item.version }}
          </option>
        </select>
      </div>
      <div
        id="tool-detail-panel"
        class="modal-body tool-details-body"
        role="tabpanel"
        :aria-labelledby="'tool-detail-tab-' + tc.detailTab"
      >
        <template v-if="tc.detailTab === 'guide'"
          ><section>
            <h3>{{ t("tools.details.purposeHeading") }}</h3>
            <p class="tools-prose">{{ tool.purpose }}</p>
          </section>
          <section>
            <h3>{{ t("tools.details.instructionsHeading") }}</h3>
            <p class="tools-prose">{{ tool.instructions }}</p>
          </section>
          <section>
            <h3>{{ t("tools.details.examplesHeading") }}</h3>
            <ul v-if="tool.examples.length">
              <li v-for="(example, index) in tool.examples" :key="index">
                <code>{{ example }}</code>
              </li>
            </ul>
            <p v-else class="mcp-note">{{ t("tools.details.noExamples") }}</p>
          </section>
          <section>
            <h3>{{ t("tools.details.dependenciesHeading") }}</h3>
            <ul v-if="tool.dependencies.length">
              <li v-for="(dependency, index) in tool.dependencies" :key="index">
                {{ dependency }}
              </li>
            </ul>
            <p v-else class="mcp-note">
              {{ t("tools.details.noDependencies") }}
            </p>
          </section></template
        >
        <template v-else-if="version"
          ><section
            v-for="(pkg, index) in version.packages"
            :key="index"
            class="tool-details-package"
          >
            <h3>
              {{ t("tools.details.packageHeading", { index: index + 1 }) }}
            </h3>
            <template v-if="tc.detailTab === 'packages'"
              ><dl class="tools-facts">
                <dt>{{ t("tools.details.platformRange") }}</dt>
                <dd>
                  <div v-for="(platform, i) in pkg.tool.platforms" :key="i">
                    {{ platform.os }} / {{ platform.arch }}
                    {{ platform.os_versions || "" }}
                  </div>
                </dd>
                <dt>{{ t("tools.details.fileDigest") }}</dt>
                <dd class="font-mono">{{ pkg.tool.package.sha256 }}</dd>
                <dt>{{ t("tools.details.fileSize") }}</dt>
                <dd>
                  {{
                    t("tools.details.bytesUnit", {
                      size: pkg.tool.package.size.toLocaleString(),
                    })
                  }}
                </dd>
                <dt>{{ t("tools.details.fileVerification") }}</dt>
                <dd>
                  <span
                    class="badge"
                    :class="pkg.file_verified ? 'badge-online' : 'badge-info'"
                    >{{
                      pkg.file_verified
                        ? t("tools.list.verified")
                        : t("tools.list.pendingVerify")
                    }}</span
                  >
                </dd>
                <dt>{{ t("tools.details.execInterface") }}</dt>
                <dd>{{ pkg.tool.startup.interface }}</dd>
                <dt>{{ t("tools.details.adapterMode") }}</dt>
                <dd>
                  {{
                    t("tools.details.adapterValue", {
                      effective: c.browserAdapterFacts(pkg.tool.startup)
                        .effective,
                      source: c.browserAdapterFacts(pkg.tool.startup).source,
                    })
                  }}
                </dd>
              </dl>
              <p
                v-if="c.browserAdapterFacts(pkg.tool.startup).legacy"
                class="mcp-error"
              >
                {{ t("tools.details.legacyAdapterWarning") }}
              </p></template
            ><template v-else
              ><p class="mcp-note">
                {{
                  t("tools.details.testCoverageNote", {
                    platforms: pkg.tool.platforms
                      .map((platform) => platform.os + " / " + platform.arch)
                      .join(", "),
                  })
                }}
              </p>
              <article
                v-for="(test, i) in pkg.tests"
                :key="i"
                class="tool-test-record"
              >
                <div class="action-row">
                  <strong>{{ test.os }} / {{ test.arch }}</strong
                  ><span
                    class="badge"
                    :class="
                      test.status === 'passed'
                        ? 'badge-online'
                        : test.status === 'failed'
                          ? 'badge-danger'
                          : 'badge-info'
                    "
                    >{{ statusLabels[test.status] || test.status }}</span
                  ><span>{{
                    test.desktop
                      ? t("tools.details.desktopInteractive")
                      : t("tools.details.headless")
                  }}</span>
                </div>
                <p class="tools-prose">{{ test.environment }}</p>
                <p class="tools-prose">{{ test.result }}</p>
                <time class="mcp-note">{{
                  c.formatApiDate(test.tested_at)
                }}</time>
              </article>
              <p v-if="!pkg.tests.length" class="mcp-note">
                {{ t("tools.details.noTestsNote") }}
              </p>
              <button
                class="btn btn-secondary"
                :disabled="tc.busy || tc.loading"
                @click="
                  c.openToolPlatformTest(
                    tool.id,
                    version.version,
                    pkg.tool.package.sha256,
                  )
                "
              >
                {{ t("tools.details.registerTestBtn") }}
              </button></template
            >
          </section>
          <p v-if="!version.packages.length" class="mcp-note">
            {{ t("tools.details.noPackagesNote") }}
          </p></template
        >
        <p v-else class="mcp-note">{{ t("tools.details.noVersionsNote") }}</p>
      </div>
      <footer class="modal-footer">
        <button type="button" class="btn btn-secondary" @click="c.closeModal()">
          {{ t("common.close") }}</button
        ><button
          type="button"
          class="btn btn-primary"
          :disabled="tc.busy || tc.loading"
          @click="c.openToolCenterEditor(tool.id)"
        >
          {{ t("tools.details.editToolBtn") }}
        </button>
      </footer>
    </template>
    <div v-else class="modal-body">
      <p>{{ t("tools.details.missingToolNote") }}</p>
    </div>
  </ModalShell>
</template>

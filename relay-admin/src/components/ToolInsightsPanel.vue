<script setup lang="ts">
import { computed, onMounted } from "vue";
import {
  Activity,
  AlertTriangle,
  ArrowRight,
  CheckCircle2,
  Clock,
  Filter,
  Lightbulb,
  MessageSquareWarning,
  RefreshCw,
  Terminal,
  X,
} from "@lucide/vue";
import * as c from "../services/operations";
import type {
  ToolFeedbackEntry,
  ToolFeedbackPage,
  ToolTelemetryOverview,
} from "../models";
import EmptyState from "./EmptyState.vue";

const tc = c.state.toolCenter;
const stats = computed(() => tc.stats as ToolTelemetryOverview | null);
const feedback = computed(() => tc.feedback as ToolFeedbackPage | null);
const dayPresets = [7, 30, 90] as const;

const toolOptions = computed(() => {
  const ids = new Set<string>();
  for (const tool of tc.snapshot?.tools || []) ids.add(tool.id);
  for (const row of stats.value?.by_tool || []) ids.add(row.tool_id);
  return Array.from(ids).sort();
});

const totalNonSuccess = computed(() =>
  Math.max(
    1,
    (stats.value?.error_distribution || []).reduce(
      (sum, item) => sum + item.count,
      0,
    ),
  ),
);

function formatPercent(rate: number | null | undefined) {
  if (rate == null || Number.isNaN(rate)) return "—";
  return `${(rate * 100).toFixed(1)}%`;
}

function formatDuration(ms: number | null | undefined) {
  if (!ms) return "0 ms";
  if (ms >= 1000) return `${(ms / 1000).toFixed(2)} s`;
  return `${ms} ms`;
}

function formatPlatform(
  osFamily: string,
  arch: string,
  windowsBuild: number | null,
) {
  const base = [osFamily, arch].filter(Boolean).join(" / ") || "未知环境";
  return windowsBuild ? `${base} · Build ${windowsBuild}` : base;
}

function rateTone(rate: number | null | undefined) {
  if (rate == null) return "neutral";
  if (rate >= 0.9) return "online";
  if (rate >= 0.7) return "degraded";
  return "danger";
}

function rateWidth(rate: number | null | undefined) {
  if (rate == null || Number.isNaN(rate)) return "0%";
  return `${Math.max(4, Math.min(100, Math.round(rate * 100)))}%`;
}

function problemLabel(code: string) {
  return (
    (c.TOOL_PROBLEM_LABELS as Record<string, string>)[code] || code || "其他"
  );
}

function feedbackStatusLabel(status: string) {
  return (
    (c.TOOL_FEEDBACK_STATUS_LABELS as Record<string, string>)[status] || status
  );
}

function opKindLabel(kind: string) {
  return (c.TOOL_OP_KIND_LABELS as Record<string, string>)[kind] || kind;
}

function feedbackBadgeClass(status: string) {
  if (status === "resolved") return "badge-online";
  if (status === "ignored") return "badge-offline";
  return "badge-degraded";
}

function toggleToolFilter(toolId: string) {
  tc.insightsToolId = tc.insightsToolId === toolId ? "" : toolId;
  void c.refreshToolInsights();
}

function clearToolFilter() {
  if (!tc.insightsToolId) return;
  tc.insightsToolId = "";
  void c.refreshToolInsights();
}

function scrollToFeedback() {
  document
    .getElementById("tools-feedback-inbox")
    ?.scrollIntoView({ behavior: "smooth", block: "start" });
}

function selectDays(days: number) {
  if (tc.insightsDays === days) return;
  tc.insightsDays = days;
  void c.refreshToolStats();
}

function onToolChange(value: string) {
  tc.insightsToolId = value;
  void c.refreshToolInsights();
}

function onFeedbackStatusChange(value: string) {
  tc.feedbackStatus = value;
  void c.refreshToolFeedback();
}

function onFeedbackProblemChange(value: string) {
  tc.feedbackProblemType = value;
  void c.refreshToolFeedback();
}

function canMark(item: ToolFeedbackEntry, next: string) {
  return item.status !== next && tc.feedbackUpdatingId !== item.id;
}

onMounted(() => {
  void c.refreshToolInsights();
});
</script>

<template>
  <div class="tools-insights">
    <div class="insights-control-bar" role="region" aria-label="统计筛选条件">
      <div class="insights-control-left">
        <div class="insights-segmented" role="group" aria-label="统计时间范围">
          <button
            v-for="days in dayPresets"
            :key="days"
            type="button"
            class="insights-seg-btn"
            :class="{ active: tc.insightsDays === days }"
            :aria-pressed="tc.insightsDays === days"
            @click="selectDays(days)"
          >
            近 {{ days }} 天
          </button>
        </div>

        <div class="insights-tool-select">
          <Filter :size="14" class="insights-select-icon" aria-hidden="true" />
          <label for="insights-tool-filter" class="sr-only">按工具筛选</label>
          <select
            id="insights-tool-filter"
            class="select"
            :value="tc.insightsToolId"
            @change="onToolChange(($event.target as HTMLSelectElement).value)"
          >
            <option value="">全部工具</option>
            <option v-for="id in toolOptions" :key="id" :value="id">
              {{ id }}
            </option>
          </select>
        </div>

        <button
          v-if="tc.insightsToolId"
          type="button"
          class="insights-active-chip"
          @click="clearToolFilter()"
        >
          <span class="font-mono">{{ tc.insightsToolId }}</span>
          <X :size="13" aria-hidden="true" />
        </button>
      </div>

      <button
        type="button"
        class="btn btn-secondary btn-sm insights-refresh-btn"
        :disabled="tc.insightsLoading || tc.feedbackLoading"
        @click="c.refreshToolInsights()"
      >
        <RefreshCw
          :size="14"
          :class="{ 'icon-spin': tc.insightsLoading || tc.feedbackLoading }"
          aria-hidden="true"
        />
        <span>刷新数据</span>
      </button>
    </div>

    <p v-if="tc.insightsError" class="mcp-error" role="alert">
      {{ tc.insightsError }}
    </p>

    <div class="metrics-grid insights-metrics-grid">
      <article class="card stat-card insights-kpi-card">
        <div class="stat-header">
          <span>实际执行次数</span>
          <span class="stat-icon-wrap stat-icon-info" aria-hidden="true">
            <Activity :size="16" />
          </span>
        </div>
        <strong class="stat-value font-mono insights-tabular">
          {{ stats?.summary.executed_count ?? 0 }}
        </strong>
        <div class="stat-footer">
          <span>
            总请求 {{ stats?.summary.total_invocations ?? 0 }} · 策略拒绝
            {{ stats?.summary.rejected_count ?? 0 }}
          </span>
        </div>
      </article>

      <article class="card stat-card insights-kpi-card">
        <div class="stat-header">
          <span>执行成功率</span>
          <span
            class="stat-icon-wrap"
            :class="'stat-icon-' + rateTone(stats?.summary.success_rate)"
            aria-hidden="true"
          >
            <CheckCircle2 :size="16" />
          </span>
        </div>
        <strong class="stat-value font-mono insights-tabular">
          {{ formatPercent(stats?.summary.success_rate) }}
        </strong>
        <div class="insights-kpi-meter" aria-hidden="true">
          <div
            class="insights-kpi-meter-fill"
            :class="'tone-' + rateTone(stats?.summary.success_rate)"
            :style="{ width: rateWidth(stats?.summary.success_rate) }"
          ></div>
        </div>
        <div class="stat-footer">
          <span>
            成功 {{ stats?.summary.success_count ?? 0 }} · 失败
            {{ stats?.summary.failed_count ?? 0 }}（不含策略拒绝）
          </span>
        </div>
      </article>

      <article class="card stat-card insights-kpi-card">
        <div class="stat-header">
          <span>平均执行耗时</span>
          <span class="stat-icon-wrap stat-icon-purple" aria-hidden="true">
            <Clock :size="16" />
          </span>
        </div>
        <strong class="stat-value font-mono insights-tabular">
          {{ formatDuration(stats?.summary.avg_duration_ms) }}
        </strong>
        <div class="stat-footer">
          <span>覆盖启动、受控验证与子操作调用</span>
        </div>
      </article>

      <button
        type="button"
        class="card stat-card stat-card-link insights-kpi-card insights-stat-button"
        @click="scrollToFeedback()"
      >
        <div class="stat-header">
          <span>待处理问题反馈</span>
          <span
            class="stat-icon-wrap"
            :class="
              (stats?.summary.open_feedback_count ?? 0) > 0
                ? 'stat-icon-degraded'
                : 'stat-icon-neutral'
            "
            aria-hidden="true"
          >
            <MessageSquareWarning :size="16" />
          </span>
        </div>
        <strong class="stat-value font-mono insights-tabular">
          {{ stats?.summary.open_feedback_count ?? 0 }}
        </strong>
        <div class="stat-footer">
          <span>前往下方问题反馈箱处理</span>
          <ArrowRight :size="14" class="stat-arrow" aria-hidden="true" />
        </div>
      </button>
    </div>

    <section class="table-container insights-section">
      <div class="table-header-bar insights-table-header">
        <div>
          <h2 class="section-title">工具使用概览</h2>
        </div>
        <div class="insights-header-meta">
          <span class="table-helper-text">
            点击行可按工具联动筛选下方错误与反馈
          </span>
          <button
            v-if="tc.insightsToolId"
            type="button"
            class="btn btn-ghost btn-sm"
            @click="clearToolFilter()"
          >
            显示全部工具
          </button>
        </div>
      </div>
      <div
        v-if="stats?.by_tool?.length"
        class="table-wrapper"
        role="region"
        aria-label="按工具版本汇总统计"
        tabindex="0"
      >
        <table class="ops-table insights-tool-table">
          <thead>
            <tr>
              <th>工具 / 版本</th>
              <th>操作次数（启动 / 调用）</th>
              <th>成功 / 失败 / 拒绝</th>
              <th>执行成功率</th>
              <th>平均耗时</th>
              <th>待处理反馈</th>
              <th>最近使用</th>
            </tr>
          </thead>
          <tbody>
            <tr
              v-for="row in stats.by_tool"
              :key="row.tool_id + '@' + row.version"
              class="insights-clickable-row"
              :class="{ active: tc.insightsToolId === row.tool_id }"
              @click="toggleToolFilter(row.tool_id)"
            >
              <td>
                <strong class="table-primary-text font-mono">{{
                  row.tool_id
                }}</strong>
                <div class="table-secondary-text font-mono">
                  v{{ row.version }}
                </div>
              </td>
              <td class="font-mono insights-tabular">
                {{ row.start_count }} / {{ row.call_count }}
                <span v-if="row.validate_count" class="table-secondary-text">
                  （验证 {{ row.validate_count }}）
                </span>
              </td>
              <td class="font-mono insights-tabular">
                <span class="insights-num-ok">{{ row.success_count }}</span> /
                <span class="insights-num-fail">{{ row.failed_count }}</span> /
                <span class="table-secondary-text">{{
                  row.rejected_count
                }}</span>
              </td>
              <td>
                <div class="insights-rate-cell">
                  <div class="insights-mini-track" aria-hidden="true">
                    <div
                      class="insights-mini-fill"
                      :class="'tone-' + rateTone(row.success_rate)"
                      :style="{ width: rateWidth(row.success_rate) }"
                    ></div>
                  </div>
                  <span
                    class="badge badge-compact font-mono insights-tabular"
                    :class="
                      rateTone(row.success_rate) === 'online'
                        ? 'badge-online'
                        : rateTone(row.success_rate) === 'degraded'
                          ? 'badge-degraded'
                          : rateTone(row.success_rate) === 'danger'
                            ? 'badge-danger'
                            : 'badge-offline'
                    "
                  >
                    {{ formatPercent(row.success_rate) }}
                  </span>
                </div>
              </td>
              <td class="font-mono insights-tabular">
                {{ formatDuration(row.avg_duration_ms) }}
              </td>
              <td>
                <span
                  class="badge badge-compact"
                  :class="
                    row.open_feedback_count > 0
                      ? 'badge-degraded'
                      : 'badge-offline'
                  "
                >
                  {{ row.open_feedback_count }} 条
                </span>
              </td>
              <td class="font-mono table-secondary-text insights-tabular">
                {{ c.formatApiDate(row.last_used_at) }}
              </td>
            </tr>
          </tbody>
        </table>
      </div>
      <EmptyState
        v-else
        :title="tc.insightsLoading ? '正在读取使用统计…' : '暂无工具调用记录'"
        description="工具通过中继启动或调用后，系统会自动汇总次数、成功率与耗时。"
      />
    </section>

    <div class="insights-split">
      <section class="card insights-panel">
        <div class="card-header-row">
          <h2 class="section-title">失败与拒绝原因分布</h2>
          <span class="table-helper-text">占异常总数比例</span>
        </div>
        <ul v-if="stats?.error_distribution?.length" class="insights-bar-list">
          <li
            v-for="item in stats.error_distribution"
            :key="item.outcome + ':' + item.error_code"
            class="insights-bar-item"
          >
            <div class="insights-bar-head">
              <div class="insights-bar-label">
                <span class="font-mono insights-code-name">{{
                  item.error_code
                }}</span>
                <span
                  class="badge badge-compact"
                  :class="
                    item.outcome === 'rejected' ? 'badge-info' : 'badge-danger'
                  "
                >
                  {{ item.outcome === "rejected" ? "策略拒绝" : "执行失败" }}
                </span>
              </div>
              <div class="insights-bar-count font-mono insights-tabular">
                <strong>{{ item.count }}</strong>
                <span class="table-secondary-text">
                  ({{ Math.round((item.count / totalNonSuccess) * 100) }}%)
                </span>
              </div>
            </div>
            <div class="insights-bar-track" aria-hidden="true">
              <div
                class="insights-bar-fill"
                :class="
                  item.outcome === 'rejected' ? 'fill-info' : 'fill-danger'
                "
                :style="{
                  width: `${Math.max(6, Math.round((item.count / totalNonSuccess) * 100))}%`,
                }"
              ></div>
            </div>
          </li>
        </ul>
        <p v-else class="mcp-note">所选时间范围内无失败或拒绝记录。</p>
      </section>

      <section class="card insights-panel">
        <div class="card-header-row">
          <h2 class="section-title">系统与 Windows Build 失败分布</h2>
          <span class="table-helper-text">按失败数排序</span>
        </div>
        <div
          v-if="stats?.platform_failures?.length"
          class="table-wrapper"
          role="region"
          aria-label="平台与 Windows Build 失败分布"
          tabindex="0"
        >
          <table class="ops-table insights-compact-table">
            <thead>
              <tr>
                <th>目标环境 / Build</th>
                <th>失败 / 执行</th>
                <th>失败率</th>
              </tr>
            </thead>
            <tbody>
              <tr v-for="(item, idx) in stats.platform_failures" :key="idx">
                <td class="font-mono">
                  <span>{{
                    [item.os_family, item.arch].filter(Boolean).join(" / ") ||
                    "未知环境"
                  }}</span>
                  <span
                    v-if="item.windows_build"
                    class="tag insights-build-tag font-mono"
                  >
                    Build {{ item.windows_build }}
                  </span>
                </td>
                <td class="font-mono insights-tabular">
                  <span class="insights-num-fail">{{ item.failed_count }}</span>
                  / {{ item.executed_count }}
                </td>
                <td>
                  <div class="insights-rate-cell">
                    <div class="insights-mini-track" aria-hidden="true">
                      <div
                        class="insights-mini-fill tone-danger"
                        :style="{
                          width: item.executed_count
                            ? `${Math.max(6, Math.round((item.failed_count / item.executed_count) * 100))}%`
                            : '0%',
                        }"
                      ></div>
                    </div>
                    <span class="font-mono insights-tabular">
                      {{
                        item.executed_count
                          ? `${((item.failed_count / item.executed_count) * 100).toFixed(1)}%`
                          : "—"
                      }}
                    </span>
                  </div>
                </td>
              </tr>
            </tbody>
          </table>
        </div>
        <p v-else class="mcp-note">所选时间范围内无平台级执行失败。</p>
      </section>
    </div>

    <section class="table-container insights-section">
      <div class="table-header-bar insights-table-header">
        <h2 class="section-title">
          <AlertTriangle :size="16" aria-hidden="true" />
          <span>最近自动采集失败摘要（兜底层）</span>
        </h2>
        <span class="table-helper-text">
          中继旁路自动脱敏截断，不含业务参数与输出正文
        </span>
      </div>
      <div
        v-if="stats?.recent_failures?.length"
        class="table-wrapper"
        role="region"
        aria-label="最近自动采集失败摘要"
        tabindex="0"
      >
        <table class="ops-table insights-failures-table">
          <thead>
            <tr>
              <th>时间</th>
              <th>工具 / 操作</th>
              <th>错误码</th>
              <th>脱敏摘要</th>
              <th>环境 / 耗时</th>
            </tr>
          </thead>
          <tbody>
            <tr v-for="item in stats.recent_failures" :key="item.id">
              <td class="font-mono table-secondary-text insights-tabular">
                {{ c.formatApiDate(item.occurred_at) }}
              </td>
              <td>
                <div class="font-mono table-primary-text">
                  {{ item.tool_id }}@{{ item.version }}
                </div>
                <div class="table-secondary-text">
                  {{ opKindLabel(item.op_kind)
                  }}{{ item.tool_name ? ` · ${item.tool_name}` : "" }}
                </div>
              </td>
              <td>
                <span
                  class="badge badge-compact"
                  :class="
                    item.outcome === 'rejected' ? 'badge-info' : 'badge-danger'
                  "
                >
                  {{ item.error_code || "unknown" }}
                </span>
              </td>
              <td class="insights-wrap-cell">
                {{ item.error_summary || "无附加摘要" }}
              </td>
              <td class="font-mono table-secondary-text insights-tabular">
                <div>
                  {{
                    formatPlatform(
                      item.os_family,
                      item.arch,
                      item.windows_build,
                    )
                  }}
                </div>
                <div>{{ formatDuration(item.duration_ms) }}</div>
              </td>
            </tr>
          </tbody>
        </table>
      </div>
      <EmptyState
        v-else
        title="最近无失败记录"
        description="当工具启动、调用失败或被策略拒绝时，中继会自动记录一条脱敏摘要。"
      />
    </section>

    <section id="tools-feedback-inbox" class="card insights-feedback-section">
      <div class="insights-feedback-header">
        <div>
          <h2 class="section-title">
            <MessageSquareWarning :size="18" aria-hidden="true" />
            <span>问题反馈箱（主动补充）</span>
            <span v-if="feedback?.open_count" class="badge badge-degraded">
              {{ feedback.open_count }} 条待处理
            </span>
          </h2>
          <p class="page-desc">
            收集 AI 通过 <code>report_tool_issue</code>
            上报的字段缺失、文档误导、超时与被迫回退场景。
          </p>
        </div>
        <div class="insights-feedback-filters">
          <label for="feedback-status-filter" class="sr-only">反馈状态</label>
          <select
            id="feedback-status-filter"
            class="select"
            :value="tc.feedbackStatus"
            @change="
              onFeedbackStatusChange(($event.target as HTMLSelectElement).value)
            "
          >
            <option value="open">待处理</option>
            <option value="resolved">已解决</option>
            <option value="ignored">已忽略</option>
            <option value="all">全部状态</option>
          </select>

          <label for="feedback-problem-filter" class="sr-only">问题类型</label>
          <select
            id="feedback-problem-filter"
            class="select"
            :value="tc.feedbackProblemType"
            @change="
              onFeedbackProblemChange(
                ($event.target as HTMLSelectElement).value,
              )
            "
          >
            <option value="">全部类型</option>
            <option
              v-for="(label, key) in c.TOOL_PROBLEM_LABELS"
              :key="key"
              :value="key"
            >
              {{ label }}
            </option>
          </select>
        </div>
      </div>

      <p v-if="tc.feedbackError" class="mcp-error" role="alert">
        {{ tc.feedbackError }}
      </p>

      <div v-if="feedback?.items?.length" class="insights-feedback-list">
        <article
          v-for="item in feedback.items"
          :key="item.id"
          class="insights-feedback-card"
          :class="'status-' + item.status"
        >
          <header class="insights-feedback-meta">
            <div class="insights-feedback-tags">
              <strong class="font-mono insights-feedback-tool">
                {{ item.tool_id }}@{{ item.version }}
              </strong>
              <span v-if="item.tool_name" class="tag font-mono">
                {{ item.tool_name }}
              </span>
              <span class="badge badge-info badge-compact">
                {{ problemLabel(item.problem_type) }}
              </span>
              <span
                class="badge badge-compact"
                :class="feedbackBadgeClass(item.status)"
              >
                {{ feedbackStatusLabel(item.status) }}
              </span>
            </div>
            <div class="insights-feedback-submeta font-mono">
              <span>{{
                formatPlatform(item.os_family, item.arch, item.windows_build)
              }}</span>
              <span aria-hidden="true">·</span>
              <span>{{ item.reporter_tag || "mcp" }}</span>
              <span aria-hidden="true">·</span>
              <time>{{ c.formatApiDate(item.created_at) }}</time>
            </div>
          </header>

          <p class="insights-feedback-summary">{{ item.summary }}</p>

          <div v-if="item.sanitized_error" class="insights-feedback-block">
            <span class="insights-block-label">
              <Terminal :size="13" aria-hidden="true" />
              <span>脱敏报错要点</span>
            </span>
            <pre class="insights-feedback-code">{{ item.sanitized_error }}</pre>
          </div>

          <div v-if="item.suggested_fix" class="insights-feedback-block">
            <span class="insights-block-label">
              <Lightbulb :size="13" aria-hidden="true" />
              <span>改进建议</span>
            </span>
            <p class="insights-feedback-fix">{{ item.suggested_fix }}</p>
          </div>

          <footer class="insights-feedback-actions">
            <button
              v-if="item.status !== 'resolved'"
              type="button"
              class="btn btn-primary btn-sm"
              :disabled="!canMark(item, 'resolved')"
              @click="c.updateToolFeedbackStatus(item.id, 'resolved')"
            >
              标记已解决
            </button>
            <button
              v-if="item.status !== 'ignored'"
              type="button"
              class="btn btn-secondary btn-sm"
              :disabled="!canMark(item, 'ignored')"
              @click="c.updateToolFeedbackStatus(item.id, 'ignored')"
            >
              忽略
            </button>
            <button
              v-if="item.status !== 'open'"
              type="button"
              class="btn btn-secondary btn-sm"
              :disabled="!canMark(item, 'open')"
              @click="c.updateToolFeedbackStatus(item.id, 'open')"
            >
              重新打开
            </button>
          </footer>
        </article>
      </div>
      <EmptyState
        v-else
        :title="tc.feedbackLoading ? '正在读取问题反馈…' : '暂无匹配的问题反馈'"
        description="AI 调用 report_tool_issue 上报脱敏反馈后，会显示在这里供集中跟踪和关闭。"
      />
    </section>
  </div>
</template>

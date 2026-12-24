<script setup lang="ts">
import { computed, ref, watch } from "vue";
import * as c from "../services/operations";
import ColumnPicker from "../components/ColumnPicker.vue";
import SessionsTable from "../components/SessionsTable.vue";

const page = ref(1);
const pageSize = ref(25);

const rows = computed(() => c.filteredSessions());
const empty = computed(() => c.sessionEmptyState(true));
const showWaitingNotice = computed(
  () =>
    rows.value.length > 0 &&
    !c.hasActiveSessionFilters() &&
    c.isControllerWaitingForPairing(),
);

const totalPages = computed(() =>
  Math.max(1, Math.ceil(rows.value.length / pageSize.value)),
);
const currentPage = computed(() =>
  Math.min(totalPages.value, Math.max(1, page.value)),
);
const pagedRows = computed(() =>
  rows.value.slice(
    (currentPage.value - 1) * pageSize.value,
    currentPage.value * pageSize.value,
  ),
);

watch(
  () => [
    c.state.filters.keyword,
    c.state.filters.status,
    c.state.filters.controllerType,
    c.state.filters.permissionMode,
    pageSize.value,
  ],
  () => {
    page.value = 1;
  },
);
</script>
<template>
  <div class="content-container table-page-viewport">
    <header class="page-header">
      <div>
        <h1 class="page-title" tabindex="-1">会话管理</h1>
        <p class="page-desc">
          查看连接状态、授权范围和会话活动，点击任意行可查看完整详情。
        </p>
      </div>
      <div class="page-header-actions">
        <span v-if="showWaitingNotice" class="badge badge-info">
          <span class="badge-dot" aria-hidden="true"></span>
          控制端已连接，等待配对设备
        </span>
        <button
          class="btn btn-secondary btn-sm"
          @click="c.openModal('purgeClosedSessions')"
        >
          清除已关闭记录
        </button>
      </div>
    </header>

    <div class="filter-toolbar tools-toolbar compact-toolbar">
      <div class="input-group toolbar-search">
        <label class="sr-only" for="session-search">搜索会话</label>
        <input
          id="session-search"
          v-model="c.state.filters.keyword"
          class="input"
          type="search"
          placeholder="搜索会话 ID、Agent、控制端名称或完整 UUID…"
        />
      </div>
      <div class="input-group toolbar-select">
        <label class="sr-only" for="session-status-filter">状态</label>
        <select
          id="session-status-filter"
          v-model="c.state.filters.status"
          class="select"
        >
          <option value="ALL">全部状态</option>
          <option value="ACTIVE">活跃</option>
          <option value="WAITING">待配对</option>
          <option value="DEGRADED">连接异常</option>
          <option value="CLOSED">已关闭</option>
        </select>
      </div>
      <div class="input-group toolbar-select">
        <label class="sr-only" for="session-controller-filter">控制器</label>
        <select
          id="session-controller-filter"
          v-model="c.state.filters.controllerType"
          class="select"
        >
          <option value="ALL">全部控制端</option>
          <option value="AI (MCP)">AI 控制端 (MCP)</option>
          <option value="Human">人工运维端</option>
          <option value="None">未绑定</option>
        </select>
      </div>
      <div class="input-group toolbar-select">
        <label class="sr-only" for="session-permission-filter">权限</label>
        <select
          id="session-permission-filter"
          v-model="c.state.filters.permissionMode"
          class="select"
        >
          <option value="ALL">全部权限</option>
          <option value="read_only">仅只读</option>
          <option value="approval_required">逐项确认</option>
          <option value="full_access">完全控制</option>
        </select>
      </div>
      <button
        v-if="c.hasActiveSessionFilters()"
        type="button"
        class="btn btn-ghost btn-sm"
        @click="c.clearSessionFilters()"
      >
        重置
      </button>
      <ColumnPicker
        scope="sessions"
        :definitions="c.sessionColumnDefinitions"
      />
    </div>

    <section class="table-container">
      <SessionsTable
        :rows="pagedRows"
        :empty-title="empty.title"
        :empty-description="empty.description"
        :show-clear-filters="empty.showClearFilters"
        @clear-filters="c.clearSessionFilters()"
      />
      <footer v-if="rows.length" class="table-pagination">
        <span role="status">
          共匹配 <strong>{{ rows.length }}</strong> /
          {{ c.sessions.length }} 条会话 · 第 {{ currentPage }} /
          {{ totalPages }} 页
        </span>
        <div class="table-pagination-controls">
          <label class="page-size-label">
            <span>每页</span>
            <select
              v-model.number="pageSize"
              class="select"
              aria-label="每页会话数"
            >
              <option :value="25">25 条</option>
              <option :value="50">50 条</option>
              <option :value="100">100 条</option>
            </select>
          </label>
          <button
            type="button"
            class="btn btn-secondary btn-sm"
            :disabled="currentPage <= 1"
            @click="page = Math.max(1, currentPage - 1)"
          >
            上一页
          </button>
          <button
            type="button"
            class="btn btn-secondary btn-sm"
            :disabled="currentPage >= totalPages"
            @click="page = Math.min(totalPages, currentPage + 1)"
          >
            下一页
          </button>
        </div>
      </footer>
    </section>
  </div>
</template>

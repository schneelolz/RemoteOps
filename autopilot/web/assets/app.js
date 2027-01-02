// Main controller for the RemoteOps Autopilot mobile-friendly Web Demo.
// Security invariants:
// - Strict DOM construction via document.createElement + textContent (zero unsafe HTML sinks).
// - Bearer Token lives ONLY in sessionStorage; cleared immediately on logout or HTTP 401.
// - Remote access code and external approval reference inputs clear immediately after submit.

import { ApiError, createApiClient } from "./api.js";
import { connectTicketEventStream } from "./sse.js";
import {
  DEFAULT_CAPABILITIES,
  describeActionKind,
  describeActionStatus,
  describeEventType,
  describeHumanConfirmation,
  describePermissionLevel,
  describeRemoteSessionStatus,
  describeTicketStatus,
  extractCandidateContextSources,
  formatByteSize,
  formatDurationMs,
  formatMicroUsd,
  formatTimestamp,
  getSafePermissionLevels,
  getSucceededReadonlyActions,
  resolveInteractivePanels,
  summarizeEvent,
  validateAttachmentFile,
} from "./state.js";

const SESSION_TOKEN_KEY = "remoteops_autopilot_bearer_token";

const store = {
  capabilities: { ...DEFAULT_CAPABILITIES },
  models: [],
  contexts: [],
  notificationChannels: [],
  tickets: [],
  ticketFilter: "all",
  nextCursor: null,
  hasMore: false,
  activeView: "list",
  selectedTicketId: null,
  activeDetail: null,
  activeNotifications: null,
  timelineEvents: [],
  seenEventSeqs: new Set(),
  createContextMode: "selected",
  createAttachments: [],
  replyAttachments: [],
  sseHandle: null,
  noticeTimer: null,
};

function byId(id) {
  return document.getElementById(id);
}

function el(tag, options = {}, ...children) {
  const node = document.createElement(tag);
  if (options.className) {
    node.className = options.className;
  }
  if (options.text !== undefined) {
    node.textContent = String(options.text);
  }
  if (options.type) {
    node.type = options.type;
  }
  if (options.value !== undefined) {
    node.value = String(options.value);
  }
  if (options.placeholder) {
    node.placeholder = options.placeholder;
  }
  if (options.attrs) {
    for (const [k, v] of Object.entries(options.attrs)) {
      if (v !== undefined && v !== null) {
        node.setAttribute(k, String(v));
      }
    }
  }
  for (const child of children) {
    if (child === null || child === undefined) {
      continue;
    }
    if (typeof child === "string") {
      node.appendChild(document.createTextNode(child));
    } else {
      node.appendChild(child);
    }
  }
  return node;
}

function getStoredToken() {
  try {
    return window.sessionStorage.getItem(SESSION_TOKEN_KEY) || "";
  } catch {
    return "";
  }
}

function setStoredToken(token) {
  try {
    if (token) {
      window.sessionStorage.setItem(SESSION_TOKEN_KEY, token);
    } else {
      window.sessionStorage.removeItem(SESSION_TOKEN_KEY);
    }
  } catch {
    // Ignore restricted storage contexts
  }
}

function clearSecretInput(inputEl, toggleBtn) {
  if (inputEl) {
    inputEl.value = "";
    inputEl.type = "password";
  }
  if (toggleBtn) {
    toggleBtn.textContent = "显示";
  }
}

function bindSecretToggle(inputEl, toggleBtn) {
  if (!inputEl || !toggleBtn) {
    return;
  }
  toggleBtn.addEventListener("click", () => {
    const showing = inputEl.type === "text";
    inputEl.type = showing ? "password" : "text";
    toggleBtn.textContent = showing ? "显示" : "隐藏";
  });
}

function revokeAttachmentList(list) {
  for (const item of list) {
    if (item.previewUrl) {
      URL.revokeObjectURL(item.previewUrl);
    }
  }
  list.length = 0;
}

function showNotice(message, tone = "info", durationMs = 4500) {
  const banner = byId("global-notice");
  if (!banner) {
    return;
  }
  if (store.noticeTimer) {
    clearTimeout(store.noticeTimer);
    store.noticeTimer = null;
  }
  banner.className = `global-notice tone-${tone}`;
  banner.textContent = String(message || "");
  if (durationMs > 0) {
    store.noticeTimer = setTimeout(() => {
      banner.classList.add("hidden");
    }, durationMs);
  }
}

function hideNotice() {
  const banner = byId("global-notice");
  if (banner) {
    banner.classList.add("hidden");
  }
}

function setSseIndicator(status) {
  const badge = byId("sse-indicator");
  if (!badge) {
    return;
  }
  const map = {
    connecting: { text: "SSE 连接中", cls: "pill pill-running" },
    connected: { text: "实时已连接", cls: "pill pill-success" },
    reconnecting: { text: "断线重连中", cls: "pill pill-warning" },
    closed: { text: "流已结束", cls: "pill pill-muted" },
    unauthorized: { text: "令牌已失效", cls: "pill pill-danger" },
    disconnected: { text: "未订阅流", cls: "pill pill-muted" },
  };
  const meta = map[status] || map.disconnected;
  badge.className = meta.cls;
  badge.textContent = meta.text;
}

function closeActiveSse() {
  if (store.sseHandle) {
    store.sseHandle.close();
    store.sseHandle = null;
  }
  setSseIndicator("disconnected");
}

function clearAllSessionState(reasonMessage = "") {
  closeActiveSse();
  setStoredToken("");
  revokeAttachmentList(store.createAttachments);
  revokeAttachmentList(store.replyAttachments);

  store.capabilities = { ...DEFAULT_CAPABILITIES };
  store.models = [];
  store.contexts = [];
  store.notificationChannels = [];
  store.tickets = [];
  store.nextCursor = null;
  store.hasMore = false;
  store.selectedTicketId = null;
  store.activeDetail = null;
  store.activeNotifications = null;
  store.timelineEvents = [];
  store.seenEventSeqs.clear();

  clearSecretInput(byId("auth-token-input"), byId("auth-token-toggle"));
  clearSecretInput(byId("create-access-code"), byId("create-code-toggle"));
  clearSecretInput(byId("detail-access-code-input"), byId("detail-code-toggle"));

  byId("app-shell")?.classList.add("hidden");
  byId("auth-screen")?.classList.remove("hidden");

  const authErr = byId("auth-error");
  if (authErr) {
    if (reasonMessage) {
      authErr.textContent = reasonMessage;
      authErr.classList.remove("hidden");
    } else {
      authErr.textContent = "";
      authErr.classList.add("hidden");
    }
  }
}

const api = createApiClient({
  getToken: getStoredToken,
  onUnauthorized: () => {
    clearAllSessionState("Bearer Token 无效或已被拒绝（HTTP 401），请重新输入。");
  },
});

// ============================================================================
// Responsive View Switching
// ============================================================================

function isDesktopLayout() {
  return window.matchMedia("(min-width: 960px)").matches;
}

function setView(view) {
  store.activeView = view;
  const listPane = byId("pane-list");
  const createPane = byId("pane-create");
  const detailPane = byId("pane-detail");

  for (const tab of document.querySelectorAll(".nav-tab")) {
    tab.classList.toggle("is-active", tab.dataset.view === view);
  }

  if (isDesktopLayout()) {
    listPane?.classList.remove("hidden");
    createPane?.classList.toggle("hidden", view !== "create");
    detailPane?.classList.toggle("hidden", view === "create");
  } else {
    listPane?.classList.toggle("hidden", view !== "list");
    createPane?.classList.toggle("hidden", view !== "create");
    detailPane?.classList.toggle("hidden", view !== "detail");
  }
}

// ============================================================================
// Bootstrap & Metadata Rendering
// ============================================================================

async function bootstrapAuthenticatedApp() {
  const [caps, modelsResp, contextsResp, channelsResp] = await Promise.all([
    api.getCapabilities(),
    api.listModels(),
    api.listContexts(),
    api.listNotificationChannels(),
  ]);

  store.capabilities = { ...DEFAULT_CAPABILITIES, ...(caps || {}) };
  store.models = Array.isArray(modelsResp?.models) ? modelsResp.models : [];
  store.contexts = Array.isArray(contextsResp?.contexts) ? contextsResp.contexts : [];
  store.notificationChannels = Array.isArray(channelsResp?.channels) ? channelsResp.channels : [];

  renderTopbarCapabilities();
  renderCreateFormMetadata();
  renderDetailModelSelectors();

  byId("auth-screen")?.classList.add("hidden");
  byId("app-shell")?.classList.remove("hidden");
  setView("list");
  await loadTicketList({ reset: true });
}

function renderTopbarCapabilities() {
  const container = byId("topbar-caps");
  if (!container) {
    return;
  }
  const caps = store.capabilities;
  const tags = [
    el("span", {
      className: "cap-tag",
      text: caps.relay_configured ? "Relay 已连接" : "离线只读模式",
    }),
    el("span", {
      className: "cap-tag",
      text: caps.allow_controlled_writes ? "受控审批写已开启" : "仅只读诊断",
    }),
  ];
  if (caps.notifications_configured) {
    tags.push(el("span", { className: "cap-tag", text: "通知已启用" }));
  }
  container.replaceChildren(...tags);
}

function populateEffortSelect(effortSelect, modelEntry, preferredEffort = null) {
  if (!effortSelect) {
    return;
  }
  const efforts = Array.isArray(modelEntry?.capabilities?.reasoning_efforts)
    ? modelEntry.capabilities.reasoning_efforts
    : [];
  const options = [el("option", { value: "", text: "默认推理档位" })];
  const effortLabels = {
    none: "无额外推理 (none)",
    low: "低档推理 (low)",
    medium: "中档推理 (medium)",
    high: "高档推理 (high)",
    max: "最高档推理 (max)",
  };
  for (const eff of efforts) {
    options.push(el("option", { value: eff, text: effortLabels[eff] || eff }));
  }
  effortSelect.replaceChildren(...options);
  if (preferredEffort && efforts.includes(preferredEffort)) {
    effortSelect.value = preferredEffort;
  } else {
    effortSelect.value = "";
  }
}

function renderCreateFormMetadata() {
  const caps = store.capabilities;
  const attHint = byId("create-attachment-hint");
  if (attHint) {
    attHint.textContent = `最多 ${caps.max_attachments} 张，单张 ≤ ${formatByteSize(caps.max_attachment_bytes)}`;
  }

  // Models & reasoning effort
  const modelSelect = byId("create-model");
  const effortSelect = byId("create-effort");
  if (modelSelect) {
    const opts = store.models.map((m) =>
      el("option", {
        value: m.profile_id,
        text: `${m.profile_id} (${m.model})${m.is_default ? " · 默认" : ""}`,
      }),
    );
    modelSelect.replaceChildren(...opts);
    const defaultModel = store.models.find((m) => m.is_default) || store.models[0];
    if (defaultModel) {
      modelSelect.value = defaultModel.profile_id;
      populateEffortSelect(effortSelect, defaultModel, defaultModel.default_reasoning_effort);
      updateCreateModelMeta(defaultModel);
    }
  }

  // Permission levels strictly driven by /api/v1/capabilities (never full_access)
  const permSelect = byId("create-permission");
  const permHint = byId("create-permission-hint");
  if (permSelect) {
    const levels = getSafePermissionLevels(caps);
    const opts = levels.map((lvl) => {
      const meta = describePermissionLevel(lvl);
      return el("option", { value: lvl, text: meta.label });
    });
    permSelect.replaceChildren(...opts);
    permSelect.disabled = levels.length <= 1;
    if (permHint) {
      permHint.textContent = caps.allow_controlled_writes
        ? "服务端已开启受控写，选择 external_approval 时每次写动作仍须逐项人工审批。"
        : "当前服务端未开启受控写能力，已自动锁定为仅只读诊断模式。";
    }
  }

  renderCreateContextsList();
  renderCreateNotificationChannels();
}

function updateCreateModelMeta(modelEntry) {
  const hint = byId("create-model-meta");
  if (!hint) {
    return;
  }
  if (!modelEntry) {
    hint.textContent = "服务端未返回可用模型目录。";
    return;
  }
  const c = modelEntry.capabilities || {};
  const visionText = c.supports_vision ? "支持识图" : "不支持图片";
  const scopeMap = {
    local: "纯本地模型",
    private_cloud: "私有云模型",
    public_cloud: "公有云模型",
  };
  const scopeText = scopeMap[c.data_scope] || String(c.data_scope || "");
  hint.textContent = `协议：${modelEntry.protocol} · ${visionText} · ${scopeText} · 上下文 ${Number(c.context_window_tokens || 0).toLocaleString()} tokens`;
}

function renderCreateContextsList() {
  const listEl = byId("create-contexts-list");
  const hintEl = byId("create-contexts-hint");
  if (!listEl) {
    return;
  }
  const enabledProjects = store.contexts.filter((c) => c.scope === "project" && c.enabled);
  const enabledGlobals = store.contexts.filter((c) => c.scope === "global" && c.enabled);

  if (hintEl) {
    const globalNote =
      enabledGlobals.length > 0
        ? `已自动生效 ${enabledGlobals.length} 项全局基线背景。`
        : "无额外全局背景。";
    const modeNote =
      store.createContextMode === "candidate"
        ? `候选自动识别模式（最多选 ${store.capabilities.max_candidate_context_sources} 项，确认前锁定只读）。`
        : "直接指定所属项目背景（可不选）。";
    hintEl.textContent = `${globalNote}${modeNote}`;
  }

  if (enabledProjects.length === 0) {
    listEl.replaceChildren(el("p", { className: "field-hint", text: "服务端暂未配置启用的项目背景。" }));
    return;
  }

  const nodes = enabledProjects.map((ctx) => {
    const cb = el("input", {
      type: "checkbox",
      value: ctx.source_id,
      attrs: { name: "create_ctx" },
    });
    const info = el(
      "div",
      { className: "stack-sm" },
      el("strong", { text: `${ctx.name} (${ctx.source_id})` }),
      el("span", {
        className: "field-hint",
        text: ctx.description || `${ctx.kind} · ${ctx.version}`,
      }),
    );
    return el("label", { className: "check-item" }, cb, info);
  });
  listEl.replaceChildren(...nodes);
}

function renderCreateNotificationChannels() {
  const section = byId("create-notify-section");
  const listEl = byId("create-notify-channels");
  const mutedCb = byId("create-notify-muted");
  if (!section || !listEl) {
    return;
  }
  const enabled = store.notificationChannels.filter((ch) => ch.enabled);
  if (enabled.length === 0) {
    if (mutedCb) {
      mutedCb.checked = true;
      mutedCb.disabled = true;
    }
    listEl.replaceChildren(
      el("p", {
        className: "field-hint",
        text: "服务端未启用外部推送通道（默认静默，页面与 SSE 为主）。",
      }),
    );
    return;
  }

  if (mutedCb) {
    mutedCb.disabled = false;
    const hasDefaults = enabled.some((ch) => ch.default_enabled);
    mutedCb.checked = !hasDefaults;
  }

  const nodes = enabled.map((ch) => {
    const cb = el("input", {
      type: "checkbox",
      value: ch.id,
      attrs: { name: "create_notify_ch" },
    });
    cb.checked = Boolean(ch.default_enabled);
    const labelText = `${ch.display_name} (${ch.kind})${ch.default_enabled ? " · 默认" : ""}`;
    return el("label", { className: "check-item" }, cb, el("span", { text: labelText }));
  });
  listEl.replaceChildren(...nodes);
}

// ============================================================================
// Attachment Picker Helpers (with strict URL.revokeObjectURL cleanup)
// ============================================================================

function renderAttachmentPreviews(containerId, list) {
  const container = byId(containerId);
  if (!container) {
    return;
  }
  const cards = list.map((item, idx) => {
    const img = el("img", {
      className: "preview-img",
      attrs: { src: item.previewUrl, alt: item.name },
    });
    const caption = el("span", {
      className: "preview-caption",
      text: `${item.name} (${formatByteSize(item.size)})`,
    });
    const statusText = item.uploadedId ? "已上传" : item.uploading ? "上传中…" : "待上传";
    const statusTag = el("span", {
      className: item.uploadedId ? "pill pill-success" : "pill pill-muted",
      text: statusText,
    });
    const removeBtn = el("button", {
      className: "btn btn-secondary btn-compact",
      type: "button",
      text: "移除",
    });
    removeBtn.addEventListener("click", () => {
      if (item.previewUrl) {
        URL.revokeObjectURL(item.previewUrl);
      }
      list.splice(idx, 1);
      renderAttachmentPreviews(containerId, list);
    });
    return el("div", { className: "preview-card" }, img, caption, statusTag, removeBtn);
  });
  container.replaceChildren(...cards);
}

async function handleFileSelection(files, targetList, previewContainerId) {
  const maxCount = Number(store.capabilities.max_attachments || 5);
  for (const file of Array.from(files || [])) {
    if (targetList.length >= maxCount) {
      showNotice(`单条消息最多只能附带 ${maxCount} 张图片`, "warning");
      break;
    }
    const validation = validateAttachmentFile(file, store.capabilities);
    if (!validation.ok) {
      showNotice(validation.reason, "danger");
      continue;
    }
    const previewUrl = URL.createObjectURL(file);
    const entry = {
      file,
      mime: validation.mime,
      name: file.name || "image",
      size: file.size,
      previewUrl,
      uploading: true,
      uploadedId: null,
    };
    targetList.push(entry);
    renderAttachmentPreviews(previewContainerId, targetList);

    try {
      const ref = await api.uploadAttachment(file, validation.mime);
      entry.uploadedId = ref.id;
      entry.uploading = false;
      renderAttachmentPreviews(previewContainerId, targetList);
    } catch (err) {
      const idx = targetList.indexOf(entry);
      if (idx !== -1) {
        URL.revokeObjectURL(entry.previewUrl);
        targetList.splice(idx, 1);
      }
      renderAttachmentPreviews(previewContainerId, targetList);
      showNotice(`上传图片失败：${err.message}`, "danger");
    }
  }
}

// ============================================================================
// Ticket List
// ============================================================================

async function loadTicketList({ reset = true } = {}) {
  try {
    const page = await api.listTickets({
      status: store.ticketFilter,
      limit: 20,
      cursor: reset ? null : store.nextCursor,
    });
    const items = Array.isArray(page?.items) ? page.items : [];
    if (reset) {
      store.tickets = items;
    } else {
      const existing = new Set(store.tickets.map((t) => t.ticket_id));
      for (const item of items) {
        if (!existing.has(item.ticket_id)) {
          store.tickets.push(item);
        }
      }
    }
    store.hasMore = Boolean(page?.has_more);
    store.nextCursor = page?.next_cursor || null;
    renderTicketList();
  } catch (err) {
    if (!(err instanceof ApiError && err.status === 401)) {
      showNotice(`加载工单列表失败：${err.message}`, "danger");
    }
  }
}

function renderTicketList() {
  const container = byId("ticket-list");
  const loadMoreBtn = byId("btn-load-more");
  if (!container) {
    return;
  }

  if (store.tickets.length === 0) {
    container.replaceChildren(
      el(
        "div",
        { className: "empty-state card" },
        el("p", { className: "empty-desc", text: "当前筛选条件下暂无工单。" }),
      ),
    );
  } else {
    const rows = store.tickets.map((ticket) => {
      const st = describeTicketStatus(ticket.status);
      const rs = describeRemoteSessionStatus(ticket.remote_session?.status);
      const btn = el(
        "button",
        {
          className: `ticket-item${ticket.ticket_id === store.selectedTicketId ? " is-selected" : ""}`,
          type: "button",
        },
        el(
          "div",
          { className: "ticket-item-top" },
          el("span", { className: "mono-id", text: ticket.ticket_id }),
          el("span", { className: `pill pill-${st.tone}`, text: st.label }),
        ),
        el(
          "div",
          { className: "ticket-item-meta" },
          el("span", { text: `远端：${rs.label}` }),
          el("span", { text: `事件 #${ticket.last_event_seq ?? 0}` }),
          el("span", { text: formatTimestamp(ticket.updated_at) }),
        ),
      );
      btn.addEventListener("click", () => {
        openTicketDetail(ticket.ticket_id);
      });
      return btn;
    });
    container.replaceChildren(...rows);
  }

  if (loadMoreBtn) {
    loadMoreBtn.classList.toggle("hidden", !store.hasMore || !store.nextCursor);
  }
}

// ============================================================================
// Ticket Detail & Live SSE Stream
// ============================================================================

async function openTicketDetail(ticketId) {
  if (!ticketId) {
    return;
  }
  const switchingTicket = store.selectedTicketId !== ticketId;
  store.selectedTicketId = ticketId;
  if (switchingTicket) {
    closeActiveSse();
    store.timelineEvents = [];
    store.seenEventSeqs.clear();
    revokeAttachmentList(store.replyAttachments);
    renderAttachmentPreviews("reply-previews", store.replyAttachments);
    clearSecretInput(byId("detail-access-code-input"), byId("detail-code-toggle"));
    byId("emergency-confirm-box")?.classList.add("hidden");
  }

  renderTicketList();
  setView("detail");

  await refreshActiveTicketDetail({ restartSse: switchingTicket });
}

async function refreshActiveTicketDetail({ restartSse = false } = {}) {
  const ticketId = store.selectedTicketId;
  if (!ticketId) {
    return;
  }
  try {
    const [detail, notifs] = await Promise.all([
      api.getTicketDetail(ticketId),
      api.getTicketNotifications(ticketId).catch(() => null),
    ]);
    if (store.selectedTicketId !== ticketId) {
      return;
    }
    store.activeDetail = detail;
    store.activeNotifications = notifs;

    // Update cached ticket list row if present
    const idx = store.tickets.findIndex((t) => t.ticket_id === ticketId);
    if (idx !== -1 && detail?.ticket) {
      store.tickets[idx] = detail.ticket;
      renderTicketList();
    }

    renderTicketDetail();
    if (restartSse || !store.sseHandle) {
      startTicketSse(ticketId);
    }
  } catch (err) {
    if (!(err instanceof ApiError && err.status === 401)) {
      showNotice(`读取工单详情失败：${err.message}`, "danger");
    }
  }
}

function startTicketSse(ticketId) {
  closeActiveSse();
  const lastSeq =
    store.timelineEvents.length > 0
      ? store.timelineEvents[store.timelineEvents.length - 1].seq
      : null;

  store.sseHandle = connectTicketEventStream({
    url: api.buildEventsUrl(ticketId),
    getToken: getStoredToken,
    initialLastEventId: lastSeq,
    shouldReconnect: () => {
      if (store.selectedTicketId !== ticketId) {
        return false;
      }
      return store.activeDetail?.ticket?.status?.state !== "closed";
    },
    onStatusChange: (status) => {
      if (store.selectedTicketId === ticketId) {
        setSseIndicator(status);
      }
    },
    onReconnectSync: async () => {
      if (store.selectedTicketId === ticketId) {
        await refreshActiveTicketDetail({ restartSse: false });
      }
    },
    onUnauthorized: () => {
      clearAllSessionState("实时流鉴权失败（HTTP 401），已清空会话令牌。");
    },
    onEvent: (frame) => {
      if (store.selectedTicketId !== ticketId) {
        return;
      }
      try {
        const parsed = JSON.parse(frame.data);
        const seqKey = String(parsed.seq ?? frame.id ?? "");
        if (seqKey && store.seenEventSeqs.has(seqKey)) {
          return;
        }
        if (seqKey) {
          store.seenEventSeqs.add(seqKey);
        }
        store.timelineEvents.push(parsed);
        renderTimeline();

        // Sync authoritative detail whenever state, action, model, session, or confirmation changes
        if (
          parsed.event_type === "status_changed" ||
          parsed.event_type === "action_planned" ||
          parsed.event_type === "action_state_changed" ||
          parsed.event_type === "approval_recorded" ||
          parsed.event_type === "approval_consumed" ||
          parsed.event_type === "approval_rejected" ||
          parsed.event_type === "remote_session_changed" ||
          parsed.event_type === "model_switched" ||
          parsed.event_type === "context_selection_confirmed" ||
          parsed.event_type === "human_confirmation_recorded"
        ) {
          refreshActiveTicketDetail({ restartSse: false });
        }
      } catch {
        // Ignore malformed SSE payloads gracefully
      }
    },
  });
}

function renderDetailModelSelectors() {
  const modelSelect = byId("detail-model-select");
  const effortSelect = byId("detail-effort-select");
  if (!modelSelect) {
    return;
  }
  const activeProfile = store.activeDetail?.checkpoint?.active_model_profile || null;
  const opts = store.models.map((m) =>
    el("option", { value: m.profile_id, text: `${m.profile_id} (${m.model})` }),
  );
  modelSelect.replaceChildren(...opts);
  const chosen =
    store.models.find((m) => m.profile_id === activeProfile) ||
    store.models.find((m) => m.is_default) ||
    store.models[0];
  if (chosen) {
    modelSelect.value = chosen.profile_id;
    populateEffortSelect(effortSelect, chosen, null);
  }
}

function renderTicketDetail() {
  const emptyEl = byId("detail-empty");
  const contentEl = byId("detail-content");
  const detail = store.activeDetail;
  if (!detail?.ticket) {
    emptyEl?.classList.remove("hidden");
    contentEl?.classList.add("hidden");
    return;
  }

  emptyEl?.classList.add("hidden");
  contentEl?.classList.remove("hidden");

  const ticket = detail.ticket;
  const cp = detail.checkpoint;
  const rs = detail.remote_session || ticket.remote_session || {};
  const stMeta = describeTicketStatus(ticket.status);
  const confMeta = describeHumanConfirmation(ticket.human_confirmation);
  const rsMeta = describeRemoteSessionStatus(rs.status);

  byId("detail-ticket-id").textContent = ticket.ticket_id;
  const statusBadge = byId("detail-status-badge");
  statusBadge.className = `pill pill-${stMeta.tone}`;
  statusBadge.textContent = stMeta.label;

  const confBadge = byId("detail-confirm-badge");
  confBadge.className = `pill pill-${confMeta.tone}`;
  confBadge.textContent = confMeta.label;

  byId("detail-updated-at").textContent =
    `修订 #${ticket.revision} · 事件 #${ticket.last_event_seq} · 更新于 ${formatTimestamp(ticket.updated_at)}`;

  byId("metric-model").textContent = cp?.active_model_profile || "-";
  const budget = cp?.budget_spent || {};
  byId("metric-steps").textContent =
    `${budget.round_steps ?? 0}/${budget.total_steps ?? 0} 步 · ${formatDurationMs(budget.total_elapsed_ms ?? 0)}`;
  byId("metric-cost").textContent =
    `${formatMicroUsd(budget.confirmed_cost_micros)} / ${formatMicroUsd(budget.estimated_cost_micros)}`;
  byId("metric-remote").textContent = rsMeta.label;

  const remoteParts = [];
  if (rs.target_device_id) {
    remoteParts.push(`设备: ${rs.target_device_id}`);
  }
  if (rs.session_id) {
    remoteParts.push(`会话: ${rs.session_id} (代际 #${rs.generation ?? 0})`);
  }
  byId("metric-remote-detail").textContent =
    remoteParts.length > 0 ? remoteParts.join(" · ") : "当前未绑定远端设备会话";

  renderDetailModelSelectors();
  renderInteractiveCards(detail);
  renderPersistentControls(detail);
  renderActionsList(detail);
  renderTimeline();
}

function renderInteractiveCards(detail) {
  const plan = resolveInteractivePanels(detail, store.timelineEvents);

  // 1. Unreconciled Unknown write action hard blocker (NEVER hidden when present!)
  const unknownCard = byId("card-unknown-reconcile");
  unknownCard?.classList.toggle("hidden", !plan.blockedByUnknown);
  if (plan.blockedByUnknown) {
    renderUnknownReconcileForms(detail, plan.unknownActions);
  }

  // 2. Approval card
  const showApproval = plan.activePanel === "approval" || plan.pendingApprovals.length > 0;
  byId("card-approval")?.classList.toggle("hidden", !showApproval);
  if (showApproval) {
    renderApprovalForms(detail, plan.pendingApprovals);
  }

  // 3. NeedInfo
  byId("card-need-info")?.classList.toggle("hidden", plan.activePanel !== "need_info");

  // 4. NeedAccessCode / SessionInvalidated
  const showAccessCode = plan.activePanel === "access_code" || plan.sessionInvalidated;
  byId("card-access-code")?.classList.toggle("hidden", !showAccessCode);
  if (showAccessCode) {
    const badge = byId("access-code-badge");
    const title = byId("access-code-title");
    const desc = byId("access-code-desc");
    if (plan.sessionInvalidated) {
      badge.textContent = "SessionInvalidated";
      title.textContent = "远端会话已失效或状态未知，请更换控制码";
      desc.textContent =
        "原远端会话已被顶替、过期或断开。请输入新的现场控制码重新配对，提交成功后输入框会立即清零。";
    } else {
      badge.textContent = "NeedAccessCode";
      title.textContent = "补填远端控制码";
      desc.textContent =
        "控制码仅在服务端内存短时用于配对，提交成功后输入框将立即清零，不落盘、不回显。";
    }
  }

  // 5. NeedContextSelection
  const showCtx = plan.activePanel === "context_selection";
  byId("card-context-selection")?.classList.toggle("hidden", !showCtx);
  if (showCtx) {
    renderContextSelectionOptions();
  }

  // 6. BudgetTopUp
  byId("card-budget-top-up")?.classList.toggle("hidden", plan.activePanel !== "budget_top_up");

  // 7. HumanTakeover
  byId("card-human-takeover")?.classList.toggle("hidden", !plan.isTakeover);

  // 8. Human final confirmation (when closed)
  byId("card-human-confirm")?.classList.toggle("hidden", !plan.isClosed);
}

function renderUnknownReconcileForms(detail, unknownActions) {
  const container = byId("unknown-actions-list");
  if (!container) {
    return;
  }
  const ticketId = detail.ticket.ticket_id;
  const readonlyVerifiers = getSucceededReadonlyActions(detail);

  const boxes = unknownActions.map((action) => {
    const kindMeta = describeActionKind(action.kind);
    const verifierSelect = el("select", { className: "select-input" });
    if (readonlyVerifiers.length === 0) {
      verifierSelect.appendChild(
        el("option", { value: "", text: "暂无已成功的只读核对动作（需先完成只读核查）" }),
      );
    } else {
      for (const ro of readonlyVerifiers) {
        verifierSelect.appendChild(
          el("option", {
            value: ro.action_id,
            text: `${ro.action_id} · ${ro.tool_name}（${ro.summary || "只读成功"}）`,
          }),
        );
      }
    }

    const manualVerifierInput = el("input", {
      className: "text-input mono-input",
      type: "text",
      placeholder: "或手动输入已成功的只读核对动作 ID",
    });

    const statusSelect = el(
      "select",
      { className: "select-input" },
      el("option", { value: "succeeded", text: "核对结论：远端已生效（succeeded）" }),
      el("option", { value: "failed", text: "核对结论：远端执行失败（failed）" }),
      el("option", { value: "cancelled", text: "核对结论：远端未执行/已取消（cancelled）" }),
    );

    const summaryInput = el("input", {
      className: "text-input",
      type: "text",
      placeholder: "填写只读核对依据与结论摘要（必填）",
    });

    const submitBtn = el("button", {
      className: "btn btn-danger btn-block",
      type: "button",
      text: "提交只读核对结论（Reconcile）",
    });

    submitBtn.addEventListener("click", async () => {
      const verifierId = (manualVerifierInput.value || verifierSelect.value || "").trim();
      const summary = summaryInput.value.trim();
      if (!verifierId) {
        showNotice("必须指定一个已成功的只读核对动作 ID（reconciled_by_action_id）", "danger");
        return;
      }
      if (!summary) {
        showNotice("请填写核对结果摘要", "warning");
        return;
      }
      submitBtn.disabled = true;
      try {
        await api.reconcileAction(ticketId, action.action_id, {
          reconciled_by_action_id: verifierId,
          final_status: statusSelect.value,
          summary,
        });
        showNotice(`已完成动作 ${action.action_id} 的核对收敛`, "success");
        await refreshActiveTicketDetail({ restartSse: false });
      } catch (err) {
        showNotice(`核对提交失败：${err.message}`, "danger");
      } finally {
        submitBtn.disabled = false;
      }
    });

    return el(
      "div",
      { className: "action-box" },
      el(
        "div",
        { className: "row-gap-sm wrap" },
        el("strong", { className: "mono-id", text: action.action_id }),
        el("span", { className: "pill pill-danger", text: `${kindMeta.label} · Unknown` }),
        el("span", { className: "pill pill-muted", text: action.tool_name }),
      ),
      el("p", { className: "timeline-body", text: action.summary || "无摘要" }),
      el("div", { className: "fingerprint-box", text: `指纹: ${action.action_fingerprint}` }),
      el("label", { className: "field-label", text: "只读核对动作 ID" }),
      verifierSelect,
      manualVerifierInput,
      el("label", { className: "field-label", text: "核对收敛终态" }),
      statusSelect,
      summaryInput,
      submitBtn,
    );
  });

  container.replaceChildren(...boxes);
}

function renderApprovalForms(detail, pendingApprovals) {
  const container = byId("approval-actions-list");
  if (!container) {
    return;
  }
  if (pendingApprovals.length === 0) {
    container.replaceChildren(
      el("p", { className: "field-hint", text: "正在同步待审批动作详情，请点击右上角「同步」。" }),
    );
    return;
  }

  const ticketId = detail.ticket.ticket_id;
  const rs = detail.remote_session || detail.ticket.remote_session || {};

  const boxes = pendingApprovals.map((action) => {
    const kindMeta = describeActionKind(action.kind);

    const basisSelect = el(
      "select",
      { className: "select-input" },
      el("option", { value: "single_approval", text: "单次控制端审批（single_approval）" }),
      el("option", {
        value: "external_approval",
        text: "外部独立人工通道审批（external_approval，须填 UUID）",
      }),
    );

    const extRefInput = el("input", {
      className: "text-input mono-input",
      type: "password",
      placeholder: "输入外部独立审批 UUID（提交即清零）",
      attrs: { autocomplete: "off", spellcheck: "false" },
    });
    const extRefToggle = el("button", {
      className: "btn btn-secondary btn-compact",
      type: "button",
      text: "显示",
    });
    bindSecretToggle(extRefInput, extRefToggle);

    const extRefGroup = el(
      "div",
      { className: "field-group hidden" },
      el("label", { className: "field-label", text: "外部审批引用（external_ref / UUID）" }),
      el("div", { className: "secret-input-row" }, extRefInput, extRefToggle),
    );

    basisSelect.addEventListener("change", () => {
      const isExt = basisSelect.value === "external_approval";
      extRefGroup.classList.toggle("hidden", !isExt);
      if (!isExt) {
        clearSecretInput(extRefInput, extRefToggle);
      }
    });

    const rejectReasonInput = el("input", {
      className: "text-input",
      type: "text",
      placeholder: "可选：若拒绝执行，填写拒绝原因",
    });

    const approveBtn = el("button", {
      className: "btn btn-success",
      type: "button",
      text: "批准执行",
    });
    const rejectBtn = el("button", {
      className: "btn btn-danger",
      type: "button",
      text: "拒绝动作",
    });

    approveBtn.addEventListener("click", async () => {
      const basis = basisSelect.value;
      const payload = {
        basis,
        expected_fingerprint: action.action_fingerprint,
      };
      if (rs.session_id) {
        payload.expected_session_id = rs.session_id;
      }
      if (rs.generation !== undefined && rs.generation !== null) {
        payload.expected_session_generation = Number(rs.generation);
      }
      if (basis === "external_approval") {
        const refVal = extRefInput.value.trim();
        if (!refVal) {
          showNotice("外部独立审批模式必须填写外部审批引用 UUID", "warning");
          return;
        }
        payload.relay_approval_id = refVal;
      }

      approveBtn.disabled = true;
      rejectBtn.disabled = true;
      try {
        await api.approveAction(ticketId, action.action_id, payload);
        clearSecretInput(extRefInput, extRefToggle);
        showNotice(`已批准动作 ${action.action_id}`, "success");
        await refreshActiveTicketDetail({ restartSse: false });
      } catch (err) {
        showNotice(`批准失败：${err.message}`, "danger");
      } finally {
        approveBtn.disabled = false;
        rejectBtn.disabled = false;
      }
    });

    rejectBtn.addEventListener("click", async () => {
      approveBtn.disabled = true;
      rejectBtn.disabled = true;
      try {
        await api.rejectAction(ticketId, action.action_id, rejectReasonInput.value.trim());
        clearSecretInput(extRefInput, extRefToggle);
        showNotice(`已拒绝动作 ${action.action_id}`, "info");
        await refreshActiveTicketDetail({ restartSse: false });
      } catch (err) {
        showNotice(`拒绝失败：${err.message}`, "danger");
      } finally {
        approveBtn.disabled = false;
        rejectBtn.disabled = false;
      }
    });

    const guardText = `TOCTOU 守卫 · 指纹: ${action.action_fingerprint} | 会话: ${rs.session_id || "-"} (代际 #${rs.generation ?? 0})`;

    return el(
      "div",
      { className: "action-box" },
      el(
        "div",
        { className: "row-gap-sm wrap" },
        el("strong", { text: action.tool_name }),
        el("span", { className: `pill pill-${kindMeta.tone}`, text: `${kindMeta.label} · ${kindMeta.risk}` }),
        el("span", { className: "mono-id", text: action.action_id }),
      ),
      el("p", { className: "timeline-body", text: action.summary || "无动作摘要" }),
      el("div", { className: "fingerprint-box", text: guardText }),
      el("label", { className: "field-label", text: "授权依据模式" }),
      basisSelect,
      extRefGroup,
      rejectReasonInput,
      el("div", { className: "control-action-row" }, approveBtn, rejectBtn),
    );
  });

  container.replaceChildren(...boxes);
}

function renderContextSelectionOptions() {
  const listEl = byId("context-confirm-list");
  if (!listEl) {
    return;
  }
  const candidateIds = extractCandidateContextSources(store.timelineEvents);
  const enabledProjects = store.contexts.filter((c) => c.scope === "project" && c.enabled);
  const choices =
    candidateIds.length > 0
      ? enabledProjects.filter((c) => candidateIds.includes(c.source_id))
      : enabledProjects;

  if (choices.length === 0) {
    listEl.replaceChildren(
      el("p", { className: "field-hint", text: "暂无可勾选的候选项目背景。" }),
    );
    return;
  }

  const nodes = choices.map((ctx) => {
    const cb = el("input", {
      type: "checkbox",
      value: ctx.source_id,
      attrs: { name: "confirm_ctx" },
    });
    return el(
      "label",
      { className: "check-item" },
      cb,
      el(
        "div",
        { className: "stack-sm" },
        el("strong", { text: `${ctx.name} (${ctx.source_id})` }),
        el("span", { className: "field-hint", text: ctx.description || ctx.version }),
      ),
    );
  });
  listEl.replaceChildren(...nodes);
}

function renderPersistentControls(detail) {
  const ticket = detail.ticket;
  const isClosed = ticket.status?.state === "closed";
  const isTakeover =
    ticket.status?.state === "waiting" && ticket.status?.detail === "human_takeover";

  const takeoverBtn = byId("btn-takeover");
  if (takeoverBtn) {
    takeoverBtn.disabled = isClosed || isTakeover;
  }
  const stopOpenBtn = byId("btn-emergency-stop-open");
  if (stopOpenBtn) {
    stopOpenBtn.disabled = isClosed;
  }
  const switchModelBtn = byId("btn-switch-model");
  if (switchModelBtn) {
    switchModelBtn.disabled = isClosed;
  }

  renderDetailNotificationControls();
}

function renderDetailNotificationControls() {
  const block = byId("detail-notify-block");
  const mutedCb = byId("detail-notify-muted");
  const channelsContainer = byId("detail-notify-channels");
  const summaryEl = byId("detail-notify-summary");
  const deliveriesEl = byId("detail-notify-deliveries");
  if (!block || !channelsContainer) {
    return;
  }

  const enabled = store.notificationChannels.filter((ch) => ch.enabled);
  const notifs = store.activeNotifications;
  const policy = notifs?.policy || { muted: true, channels: [] };

  if (enabled.length === 0) {
    if (mutedCb) {
      mutedCb.checked = true;
      mutedCb.disabled = true;
    }
    channelsContainer.replaceChildren(
      el("p", { className: "field-hint", text: "服务端未启用任何外部通知通道。" }),
    );
    byId("btn-save-notify").disabled = true;
    summaryEl.textContent = "默认静默";
  } else {
    byId("btn-save-notify").disabled = false;
    if (mutedCb) {
      mutedCb.disabled = false;
      mutedCb.checked = Boolean(policy.muted);
    }
    const selectedSet = new Set(Array.isArray(policy.channels) ? policy.channels : []);
    const nodes = enabled.map((ch) => {
      const cb = el("input", {
        type: "checkbox",
        value: ch.id,
        attrs: { name: "detail_notify_ch" },
      });
      cb.checked = selectedSet.has(ch.id);
      return el(
        "label",
        { className: "check-item" },
        cb,
        el("span", { text: `${ch.display_name} (${ch.kind})` }),
      );
    });
    channelsContainer.replaceChildren(...nodes);
    summaryEl.textContent = policy.muted
      ? "当前状态：已静音"
      : `已订阅 ${policy.channels.length} 个通道`;
  }

  if (deliveriesEl) {
    const deliveries = Array.isArray(notifs?.deliveries) ? notifs.deliveries : [];
    if (deliveries.length === 0) {
      deliveriesEl.replaceChildren();
    } else {
      const rows = deliveries.slice(0, 6).map((d) =>
        el(
          "div",
          { className: "delivery-row" },
          el("span", { text: `${d.channel} · ${d.status} (尝试 ${d.attempt_count} 次)` }),
          el("span", {
            className: "field-hint",
            text: d.last_error ? `错误: ${d.last_error}` : formatTimestamp(d.updated_at),
          }),
        ),
      );
      deliveriesEl.replaceChildren(...rows);
    }
  }
}

function renderActionsList(detail) {
  const container = byId("detail-actions-list");
  const countEl = byId("detail-actions-count");
  if (!container) {
    return;
  }
  const actions = Array.isArray(detail.actions) ? detail.actions : [];
  if (countEl) {
    countEl.textContent = `${actions.length} 条`;
  }
  if (actions.length === 0) {
    container.replaceChildren(el("p", { className: "field-hint", text: "暂无远端动作记录。" }));
    return;
  }
  const rows = actions.map((action) => {
    const st = describeActionStatus(action.status);
    const kind = describeActionKind(action.kind);
    return el(
      "div",
      { className: "action-box" },
      el(
        "div",
        { className: "row-gap-sm wrap" },
        el("strong", { text: action.tool_name }),
        el("span", { className: `pill pill-${kind.tone}`, text: kind.label }),
        el("span", { className: `pill pill-${st.tone}`, text: st.label }),
      ),
      el("p", { className: "timeline-body", text: action.summary || "" }),
      el("span", {
        className: "field-hint mono-text",
        text: `ID: ${action.action_id} · ${formatTimestamp(action.updated_at)}`,
      }),
    );
  });
  container.replaceChildren(...rows);
}

function renderTimeline() {
  const listEl = byId("detail-timeline");
  const countEl = byId("detail-timeline-count");
  if (!listEl) {
    return;
  }
  if (countEl) {
    countEl.textContent = `${store.timelineEvents.length} 条`;
  }
  if (store.timelineEvents.length === 0) {
    listEl.replaceChildren(
      el("li", { className: "field-hint", text: "等待实时事件流推送中……" }),
    );
    return;
  }
  const nodes = store.timelineEvents.map((ev) =>
    el(
      "li",
      { className: "timeline-item" },
      el(
        "div",
        { className: "timeline-item-head" },
        el(
          "div",
          { className: "row-gap-sm" },
          el("span", { className: "pill pill-info", text: describeEventType(ev.event_type) }),
          el("span", { className: "field-hint mono-text", text: `#${ev.seq ?? "-"}` }),
        ),
        el("span", { className: "field-hint", text: formatTimestamp(ev.created_at) }),
      ),
      el("p", { className: "timeline-body", text: summarizeEvent(ev) }),
    ),
  );
  listEl.replaceChildren(...nodes);
}

// ============================================================================
// Event Bindings
// ============================================================================

function initEventBindings() {
  bindSecretToggle(byId("auth-token-input"), byId("auth-token-toggle"));
  bindSecretToggle(byId("create-access-code"), byId("create-code-toggle"));
  bindSecretToggle(byId("detail-access-code-input"), byId("detail-code-toggle"));

  // Auth submit
  byId("auth-form")?.addEventListener("submit", async (e) => {
    e.preventDefault();
    const input = byId("auth-token-input");
    const errEl = byId("auth-error");
    const btn = byId("auth-submit-btn");
    const token = (input?.value || "").trim();
    if (!token) {
      return;
    }
    errEl?.classList.add("hidden");
    btn.disabled = true;
    setStoredToken(token);
    try {
      await bootstrapAuthenticatedApp();
      clearSecretInput(input, byId("auth-token-toggle"));
    } catch (err) {
      setStoredToken("");
      if (errEl) {
        errEl.textContent = err.message || "连接服务端失败";
        errEl.classList.remove("hidden");
      }
    } finally {
      btn.disabled = false;
    }
  });

  // Logout
  byId("btn-logout")?.addEventListener("click", () => {
    hideNotice();
    clearAllSessionState("");
  });

  // Mobile nav tabs
  for (const tab of document.querySelectorAll(".nav-tab")) {
    tab.addEventListener("click", () => {
      setView(tab.dataset.view || "list");
    });
  }
  window.addEventListener("resize", () => setView(store.activeView));

  // List actions
  byId("btn-refresh-list")?.addEventListener("click", () => loadTicketList({ reset: true }));
  byId("btn-open-create")?.addEventListener("click", () => setView("create"));
  byId("btn-cancel-create")?.addEventListener("click", () => setView("list"));
  byId("btn-load-more")?.addEventListener("click", () => loadTicketList({ reset: false }));

  for (const chip of document.querySelectorAll(".filter-chip")) {
    chip.addEventListener("click", () => {
      for (const other of document.querySelectorAll(".filter-chip")) {
        other.classList.toggle("is-active", other === chip);
      }
      store.ticketFilter = chip.dataset.status || "all";
      loadTicketList({ reset: true });
    });
  }

  // Create form model change -> sync effort options
  byId("create-model")?.addEventListener("change", (e) => {
    const selected = store.models.find((m) => m.profile_id === e.target.value);
    populateEffortSelect(byId("create-effort"), selected, null);
    updateCreateModelMeta(selected);
  });

  // Context mode switch (selected vs candidate)
  for (const seg of document.querySelectorAll(".seg-btn")) {
    seg.addEventListener("click", () => {
      store.createContextMode = seg.dataset.mode || "selected";
      for (const other of document.querySelectorAll(".seg-btn")) {
        other.classList.toggle("is-active", other === seg);
      }
      renderCreateContextsList();
    });
  }

  // Create form file picker
  byId("create-files")?.addEventListener("change", async (e) => {
    await handleFileSelection(e.target.files, store.createAttachments, "create-previews");
    e.target.value = "";
  });

  // Create ticket submit
  byId("create-ticket-form")?.addEventListener("submit", async (e) => {
    e.preventDefault();
    const promptEl = byId("create-prompt");
    const prompt = (promptEl?.value || "").trim();
    if (!prompt) {
      showNotice("请输入问题描述", "warning");
      return;
    }
    if (store.createAttachments.some((a) => a.uploading)) {
      showNotice("请等待图片上传完成", "warning");
      return;
    }

    const selectedCtxIds = Array.from(
      document.querySelectorAll('input[name="create_ctx"]:checked'),
    ).map((cb) => cb.value);
    if (
      store.createContextMode === "candidate" &&
      selectedCtxIds.length > Number(store.capabilities.max_candidate_context_sources || 10)
    ) {
      showNotice(
        `候选项目背景数量不能超过 ${store.capabilities.max_candidate_context_sources} 个`,
        "danger",
      );
      return;
    }

    const payload = {
      prompt,
      attachment_ids: store.createAttachments.map((a) => a.uploadedId).filter(Boolean),
      model_profile_id: byId("create-model")?.value || undefined,
      requested_permission: byId("create-permission")?.value || "read_only",
    };

    const effort = byId("create-effort")?.value || "";
    if (effort) {
      payload.reasoning_effort = effort;
    }

    if (store.createContextMode === "candidate" && selectedCtxIds.length > 0) {
      payload.candidate_context_sources = selectedCtxIds;
    } else if (selectedCtxIds.length > 0) {
      payload.selected_context_sources = selectedCtxIds;
    }

    const codeInput = byId("create-access-code");
    const rawCode = (codeInput?.value || "").trim();
    if (rawCode) {
      payload.access_code = rawCode;
    }

    const enabledChannels = store.notificationChannels.filter((ch) => ch.enabled);
    if (enabledChannels.length > 0) {
      const muted = Boolean(byId("create-notify-muted")?.checked);
      if (muted) {
        payload.notify_muted = true;
        payload.notify_channels = [];
      } else {
        const picked = Array.from(
          document.querySelectorAll('input[name="create_notify_ch"]:checked'),
        ).map((cb) => cb.value);
        payload.notify_muted = picked.length === 0;
        payload.notify_channels = picked;
      }
    }

    const submitBtn = byId("btn-submit-create");
    submitBtn.disabled = true;
    try {
      const resp = await api.createTicket(payload);
      // Immediately scrub sensitive access code input and reset form
      clearSecretInput(codeInput, byId("create-code-toggle"));
      if (promptEl) {
        promptEl.value = "";
      }
      revokeAttachmentList(store.createAttachments);
      renderAttachmentPreviews("create-previews", store.createAttachments);

      showNotice(`工单 ${resp.ticket.ticket_id} 已创建`, "success");
      await loadTicketList({ reset: true });
      await openTicketDetail(resp.ticket.ticket_id);
    } catch (err) {
      showNotice(`建单失败：${err.message}`, "danger");
    } finally {
      submitBtn.disabled = false;
    }
  });

  // Detail refresh
  byId("btn-refresh-detail")?.addEventListener("click", () =>
    refreshActiveTicketDetail({ restartSse: false }),
  );

  // NeedInfo reply
  byId("reply-files")?.addEventListener("change", async (e) => {
    await handleFileSelection(e.target.files, store.replyAttachments, "reply-previews");
    e.target.value = "";
  });

  byId("reply-form")?.addEventListener("submit", async (e) => {
    e.preventDefault();
    const ticketId = store.selectedTicketId;
    if (!ticketId) {
      return;
    }
    if (store.replyAttachments.some((a) => a.uploading)) {
      showNotice("请等待图片上传完成", "warning");
      return;
    }
    const textEl = byId("reply-text");
    const text = (textEl?.value || "").trim();
    const attachmentIds = store.replyAttachments.map((a) => a.uploadedId).filter(Boolean);
    if (!text && attachmentIds.length === 0) {
      showNotice("请输入补充说明或上传至少一张图片", "warning");
      return;
    }
    const btn = byId("btn-submit-reply");
    btn.disabled = true;
    try {
      await api.submitReply(ticketId, { text, attachment_ids: attachmentIds });
      if (textEl) {
        textEl.value = "";
      }
      revokeAttachmentList(store.replyAttachments);
      renderAttachmentPreviews("reply-previews", store.replyAttachments);
      showNotice("已发送补充回复", "success");
      await refreshActiveTicketDetail({ restartSse: false });
    } catch (err) {
      showNotice(`发送回复失败：${err.message}`, "danger");
    } finally {
      btn.disabled = false;
    }
  });

  // NeedAccessCode / SessionInvalidated
  byId("access-code-form")?.addEventListener("submit", async (e) => {
    e.preventDefault();
    const ticketId = store.selectedTicketId;
    const input = byId("detail-access-code-input");
    const code = (input?.value || "").trim();
    if (!ticketId || !code) {
      return;
    }
    const btn = byId("btn-submit-access-code");
    btn.disabled = true;
    try {
      await api.submitAccessCode(ticketId, code);
      clearSecretInput(input, byId("detail-code-toggle"));
      showNotice("已提交控制码，工单恢复运行", "success");
      await refreshActiveTicketDetail({ restartSse: false });
    } catch (err) {
      showNotice(`提交控制码失败：${err.message}`, "danger");
    } finally {
      btn.disabled = false;
    }
  });

  // NeedContextSelection
  byId("context-confirm-form")?.addEventListener("submit", async (e) => {
    e.preventDefault();
    const ticketId = store.selectedTicketId;
    if (!ticketId) {
      return;
    }
    const selected = Array.from(
      document.querySelectorAll('input[name="confirm_ctx"]:checked'),
    ).map((cb) => cb.value);
    if (selected.length === 0) {
      showNotice("请至少勾选一个项目背景来源", "warning");
      return;
    }
    const btn = byId("btn-submit-context");
    btn.disabled = true;
    try {
      await api.confirmContext(ticketId, selected);
      showNotice("已确认项目背景归属", "success");
      await refreshActiveTicketDetail({ restartSse: false });
    } catch (err) {
      showNotice(`确认项目背景失败：${err.message}`, "danger");
    } finally {
      btn.disabled = false;
    }
  });

  // BudgetTopUp
  byId("btn-top-up")?.addEventListener("click", async () => {
    const ticketId = store.selectedTicketId;
    if (!ticketId) {
      return;
    }
    const btn = byId("btn-top-up");
    btn.disabled = true;
    try {
      await api.topUp(ticketId);
      showNotice("已授权单轮预算续杯，工单继续执行", "success");
      await refreshActiveTicketDetail({ restartSse: false });
    } catch (err) {
      showNotice(`续杯失败：${err.message}`, "danger");
    } finally {
      btn.disabled = false;
    }
  });

  // HumanTakeover resume
  byId("resume-form")?.addEventListener("submit", async (e) => {
    e.preventDefault();
    const ticketId = store.selectedTicketId;
    if (!ticketId) {
      return;
    }
    const summaryEl = byId("resume-summary-input");
    const btn = byId("btn-resume-ai");
    btn.disabled = true;
    try {
      await api.resume(ticketId, (summaryEl?.value || "").trim());
      if (summaryEl) {
        summaryEl.value = "";
      }
      showNotice("已恢复 AI 继续排查", "success");
      await refreshActiveTicketDetail({ restartSse: false });
    } catch (err) {
      showNotice(`恢复 AI 失败：${err.message}`, "danger");
    } finally {
      btn.disabled = false;
    }
  });

  // Human final confirmation buttons
  for (const btn of document.querySelectorAll("[data-confirmation]")) {
    btn.addEventListener("click", async () => {
      const ticketId = store.selectedTicketId;
      if (!ticketId) {
        return;
      }
      const confirmation = btn.dataset.confirmation;
      const noteEl = byId("confirm-note-input");
      btn.disabled = true;
      try {
        await api.confirmTicket(ticketId, confirmation, (noteEl?.value || "").trim());
        if (noteEl) {
          noteEl.value = "";
        }
        showNotice("已记录人工最终确认结果", "success");
        await refreshActiveTicketDetail({ restartSse: confirmation === "reopened" });
      } catch (err) {
        showNotice(`提交确认失败：${err.message}`, "danger");
      } finally {
        btn.disabled = false;
      }
    });
  }

  // Persistent controls: model switch
  byId("detail-model-select")?.addEventListener("change", (e) => {
    const selected = store.models.find((m) => m.profile_id === e.target.value);
    populateEffortSelect(byId("detail-effort-select"), selected, null);
  });

  byId("btn-switch-model")?.addEventListener("click", async () => {
    const ticketId = store.selectedTicketId;
    if (!ticketId) {
      return;
    }
    const modelProfileId = byId("detail-model-select")?.value;
    const effort = byId("detail-effort-select")?.value || null;
    if (!modelProfileId) {
      return;
    }
    const btn = byId("btn-switch-model");
    btn.disabled = true;
    try {
      await api.switchModel(ticketId, {
        model_profile_id: modelProfileId,
        reasoning_effort: effort,
      });
      showNotice(`已切换至模型 ${modelProfileId}`, "success");
      await refreshActiveTicketDetail({ restartSse: false });
    } catch (err) {
      showNotice(`切换模型失败：${err.message}`, "danger");
    } finally {
      btn.disabled = false;
    }
  });

  // Persistent controls: human takeover
  byId("btn-takeover")?.addEventListener("click", async () => {
    const ticketId = store.selectedTicketId;
    if (!ticketId) {
      return;
    }
    const btn = byId("btn-takeover");
    btn.disabled = true;
    try {
      await api.takeover(ticketId, "mobile_web_operator_takeover");
      showNotice("已进入人工接管状态，远端会话保持连接", "info");
      await refreshActiveTicketDetail({ restartSse: false });
    } catch (err) {
      showNotice(`发起人工接管失败：${err.message}`, "danger");
    } finally {
      btn.disabled = false;
    }
  });

  // Persistent controls: emergency stop (two-step confirm)
  byId("btn-emergency-stop-open")?.addEventListener("click", () => {
    byId("emergency-confirm-box")?.classList.remove("hidden");
  });
  byId("btn-emergency-stop-cancel")?.addEventListener("click", () => {
    byId("emergency-confirm-box")?.classList.add("hidden");
  });
  byId("btn-emergency-stop-confirm")?.addEventListener("click", async () => {
    const ticketId = store.selectedTicketId;
    if (!ticketId) {
      return;
    }
    const reasonEl = byId("emergency-reason-input");
    const btn = byId("btn-emergency-stop-confirm");
    btn.disabled = true;
    try {
      const resp = await api.emergencyStop(ticketId, (reasonEl?.value || "").trim());
      if (reasonEl) {
        reasonEl.value = "";
      }
      byId("emergency-confirm-box")?.classList.add("hidden");
      const stopStatus = resp?.stop_confirmation?.status || "none";
      const relStatus = resp?.release_confirmation?.status || "none";
      showNotice(
        `紧急停止已执行（急停确认: ${stopStatus}，释放确认: ${relStatus}）`,
        stopStatus === "uncertain" || relStatus === "uncertain" ? "warning" : "info",
        6500,
      );
      await refreshActiveTicketDetail({ restartSse: false });
    } catch (err) {
      showNotice(`紧急停止失败：${err.message}`, "danger");
    } finally {
      btn.disabled = false;
    }
  });

  // Persistent controls: per-ticket notification policy save
  byId("btn-save-notify")?.addEventListener("click", async () => {
    const ticketId = store.selectedTicketId;
    if (!ticketId) {
      return;
    }
    const muted = Boolean(byId("detail-notify-muted")?.checked);
    const channels = Array.from(
      document.querySelectorAll('input[name="detail_notify_ch"]:checked'),
    ).map((cb) => cb.value);
    const btn = byId("btn-save-notify");
    btn.disabled = true;
    try {
      await api.updateTicketNotifications(ticketId, {
        muted,
        channels: muted ? [] : channels,
      });
      showNotice("已更新本工单通知策略", "success");
      await refreshActiveTicketDetail({ restartSse: false });
    } catch (err) {
      showNotice(`更新通知策略失败：${err.message}`, "danger");
    } finally {
      btn.disabled = false;
    }
  });
}

async function init() {
  initEventBindings();
  const existingToken = getStoredToken();
  if (existingToken) {
    try {
      await bootstrapAuthenticatedApp();
    } catch {
      clearAllSessionState("");
    }
  }
}

if (typeof document !== "undefined") {
  if (document.readyState === "loading") {
    document.addEventListener("DOMContentLoaded", init);
  } else {
    init();
  }
}

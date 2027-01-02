// Pure state helpers, status labels, safety gates, and formatting utilities
// for the RemoteOps Autopilot mobile-friendly Web Demo.
// Zero browser-only globals so Node 22 tests can import directly.

export const ALLOWED_IMAGE_MIME_TYPES = Object.freeze([
  "image/png",
  "image/jpeg",
  "image/webp",
  "image/gif",
]);

export const DEFAULT_CAPABILITIES = Object.freeze({
  relay_configured: false,
  allow_controlled_writes: false,
  allowed_permission_levels: ["read_only"],
  notifications_configured: false,
  max_attachments: 5,
  max_attachment_bytes: 10 * 1024 * 1024,
  max_candidate_context_sources: 10,
});

const SENSITIVE_KEY_SET = new Set([
  "access_code",
  "relay_approval_id",
  "external_ref",
  "api_key",
  "token",
  "secret",
  "password",
  "authentication_token",
  "signing_secret",
  "bot_token",
  "chat_id",
  "authorization",
]);

const WAITING_REASON_META = Object.freeze({
  need_info: {
    label: "等待补充信息",
    tone: "warning",
    summary: "AI 需要更多现场信息或截图才能继续排查。",
  },
  need_access_code: {
    label: "等待控制码",
    tone: "warning",
    summary: "需要提供或更换现场 RemoteOps 控制码以建立远端会话。",
  },
  need_approval: {
    label: "等待人工审批",
    tone: "danger",
    summary: "存在高风险变更动作待您核对指纹后决定批准或拒绝。",
  },
  need_context_selection: {
    label: "等待确认项目背景",
    tone: "warning",
    summary: "请从候选项目背景中确认当前工单归属，以解除只读锁定。",
  },
  budget_top_up: {
    label: "单轮预算触顶",
    tone: "warning",
    summary: "当前轮次步数或耗时达到软上限，可授权续杯或切换模型。",
  },
  human_takeover: {
    label: "人工接管中",
    tone: "info",
    summary: "当前已由人工接管（远端会话保持连接），处理完成后可恢复 AI 继续。",
  },
});

const CLOSE_OUTCOME_META = Object.freeze({
  resolved: { label: "AI 判定已解决", tone: "success" },
  diagnosed: { label: "已完成诊断", tone: "info" },
  unresolved: { label: "未解决", tone: "muted" },
  aborted: { label: "已中止", tone: "danger" },
});

const ACTION_STATUS_META = Object.freeze({
  planned: { label: "已规划", tone: "muted" },
  pending_approval: { label: "待审批", tone: "danger" },
  approved: { label: "已批准", tone: "info" },
  rejected: { label: "已拒绝", tone: "muted" },
  executing: { label: "执行中", tone: "running" },
  succeeded: { label: "已成功", tone: "success" },
  failed: { label: "已失败", tone: "danger" },
  cancelled: { label: "已取消", tone: "muted" },
  unknown: { label: "结果未知（待核对）", tone: "danger" },
});

const ACTION_KIND_META = Object.freeze({
  read_only: { label: "只读诊断", risk: "低风险", tone: "info" },
  write_background: { label: "后台变更", risk: "高风险写动作", tone: "danger" },
  gui_input: { label: "桌面交互", risk: "高风险键鼠", tone: "danger" },
});

const REMOTE_SESSION_META = Object.freeze({
  none: { label: "未连机", tone: "muted" },
  pairing: { label: "配对中", tone: "running" },
  active: { label: "已连机", tone: "success" },
  releasing: { label: "释放中", tone: "warning" },
  uncertain: { label: "会话状态未知", tone: "danger" },
});

const HUMAN_CONFIRMATION_META = Object.freeze({
  pending: { label: "待人工最终确认", tone: "warning" },
  confirmed_resolved: { label: "人工确认已解决", tone: "success" },
  marked_unresolved: { label: "人工标记未解决 / 放弃", tone: "muted" },
  reopened: { label: "人工已重开", tone: "info" },
});

const PERMISSION_LEVEL_META = Object.freeze({
  read_only: {
    label: "仅只读诊断（read_only）",
    shortLabel: "仅只读",
    tone: "info",
  },
  external_approval: {
    label: "受控写（逐项审批 external_approval）",
    shortLabel: "受控写（需审批）",
    tone: "warning",
  },
});

const EVENT_TYPE_LABELS = Object.freeze({
  ticket_created: "工单已创建",
  user_message: "用户补充消息",
  context_loaded: "已读取项目背景",
  context_selection_confirmed: "已确认项目背景",
  model_switched: "已切换模型",
  assistant_message: "AI 分析回复",
  tool_result: "工具执行结果",
  action_planned: "动作已规划",
  action_state_changed: "动作状态变更",
  approval_recorded: "审批已记录",
  approval_consumed: "审批已消费",
  approval_rejected: "审批已拒绝",
  remote_session_changed: "远端会话变更",
  status_changed: "工单状态变更",
  round_topped_up: "预算已续杯",
  human_confirmation_recorded: "人工最终确认",
  circuit_breaker_triggered: "熔断保护触发",
});

/**
 * Describe a TicketStatus object `{ state, detail? }` with Chinese labels and tone.
 */
export function describeTicketStatus(status) {
  if (!status || typeof status !== "object") {
    return { label: "未知状态", tone: "muted", group: "unknown", detail: null };
  }
  if (status.state === "running") {
    return { label: "运行中", tone: "running", group: "running", detail: null };
  }
  if (status.state === "waiting") {
    const meta = WAITING_REASON_META[status.detail] || {
      label: `等待处理 (${String(status.detail || "unknown")})`,
      tone: "warning",
      summary: "工单处于等待态，请按下方操作指引处理。",
    };
    return {
      label: meta.label,
      tone: meta.tone,
      group: "waiting",
      detail: status.detail || null,
      summary: meta.summary,
    };
  }
  if (status.state === "closed") {
    const meta = CLOSE_OUTCOME_META[status.detail] || {
      label: `已结束 (${String(status.detail || "unknown")})`,
      tone: "muted",
    };
    return {
      label: meta.label,
      tone: meta.tone,
      group: "closed",
      detail: status.detail || null,
    };
  }
  return { label: String(status.state || "未知"), tone: "muted", group: "unknown", detail: null };
}

export function describeWaitingReason(reason) {
  return (
    WAITING_REASON_META[reason] || {
      label: String(reason || "未知等待原因"),
      tone: "warning",
      summary: "",
    }
  );
}

export function describeActionStatus(status) {
  return ACTION_STATUS_META[status] || { label: String(status || "未知"), tone: "muted" };
}

export function describeActionKind(kind) {
  return (
    ACTION_KIND_META[kind] || {
      label: String(kind || "未知动作"),
      risk: "需核验",
      tone: "warning",
    }
  );
}

export function describeRemoteSessionStatus(status) {
  return REMOTE_SESSION_META[status] || { label: String(status || "未知"), tone: "muted" };
}

export function describeHumanConfirmation(confirmation) {
  return (
    HUMAN_CONFIRMATION_META[confirmation] || {
      label: String(confirmation || "未知"),
      tone: "muted",
    }
  );
}

export function describePermissionLevel(level) {
  if (PERMISSION_LEVEL_META[level]) {
    return PERMISSION_LEVEL_META[level];
  }
  return { label: String(level || "未知权限"), shortLabel: String(level || "未知"), tone: "muted" };
}

export function describeEventType(eventType) {
  return EVENT_TYPE_LABELS[eventType] || String(eventType || "事件");
}

/**
 * Filter allowed permission levels from server capabilities, strictly excluding full_access.
 */
export function getSafePermissionLevels(capabilities) {
  const raw = Array.isArray(capabilities?.allowed_permission_levels)
    ? capabilities.allowed_permission_levels
    : ["read_only"];
  const safe = raw.filter(
    (level) =>
      level === "read_only" ||
      (level === "external_approval" && Boolean(capabilities?.allow_controlled_writes)),
  );
  return safe.length > 0 ? safe : ["read_only"];
}

/**
 * Normalize an action entry from either `detail.actions` or `detail.checkpoint.pending_actions`.
 */
function normalizeActionItem(item) {
  if (!item || typeof item !== "object") {
    return null;
  }
  return {
    action_id: String(item.action_id || ""),
    idempotency_key: item.idempotency_key || "",
    action_fingerprint: item.action_fingerprint || item.fingerprint || "",
    approval_id: item.approval_id || null,
    kind: item.kind || "read_only",
    status: item.status || "planned",
    tool_name: item.tool_name || "",
    summary: item.summary || "",
    created_at: item.created_at || null,
    updated_at: item.updated_at || null,
    reconciled_by_action_id: item.reconciled_by_action_id || null,
  };
}

function collectUnifiedActions(detailOrActions) {
  if (Array.isArray(detailOrActions)) {
    return detailOrActions.map(normalizeActionItem).filter(Boolean);
  }
  const map = new Map();
  const primary = Array.isArray(detailOrActions?.actions) ? detailOrActions.actions : [];
  for (const raw of primary) {
    const item = normalizeActionItem(raw);
    if (item && item.action_id) {
      map.set(item.action_id, item);
    }
  }
  const pending = Array.isArray(detailOrActions?.checkpoint?.pending_actions)
    ? detailOrActions.checkpoint.pending_actions
    : [];
  for (const raw of pending) {
    const item = normalizeActionItem(raw);
    if (item && item.action_id && !map.has(item.action_id)) {
      map.set(item.action_id, item);
    }
  }
  return Array.from(map.values());
}

export function isMutatingAction(action) {
  return Boolean(action && action.kind !== "read_only");
}

/**
 * Return all unreconciled Unknown mutating actions (write_background / gui_input).
 */
export function getUnreconciledUnknownActions(detailOrActions) {
  return collectUnifiedActions(detailOrActions).filter(
    (action) => isMutatingAction(action) && action.status === "unknown",
  );
}

/**
 * Strong safety gate: true iff there is at least one unreconciled Unknown write action.
 */
export function hasUnreconciledUnknownAction(detailOrActions) {
  return getUnreconciledUnknownActions(detailOrActions).length > 0;
}

/**
 * Return all actions currently awaiting human approval.
 */
export function getPendingApprovalActions(detailOrActions) {
  return collectUnifiedActions(detailOrActions).filter(
    (action) => action.status === "pending_approval",
  );
}

/**
 * Return succeeded read-only actions that can serve as `reconciled_by_action_id`.
 */
export function getSucceededReadonlyActions(detailOrActions) {
  return collectUnifiedActions(detailOrActions).filter(
    (action) => action.kind === "read_only" && action.status === "succeeded",
  );
}

/**
 * Strong state gate: true iff the ticket is currently in HumanTakeover waiting state.
 */
export function isHumanTakeover(ticketOrDetail) {
  const status = ticketOrDetail?.ticket ? ticketOrDetail.ticket.status : ticketOrDetail?.status;
  return Boolean(status && status.state === "waiting" && status.detail === "human_takeover");
}

/**
 * Detect whether the remote session has been invalidated / replaced / became uncertain.
 */
export function isSessionInvalidated(detail, events = []) {
  const ticket = detail?.ticket || detail;
  const status = ticket?.status;
  if (status?.state === "closed") {
    return false;
  }
  const remoteSession = detail?.remote_session || ticket?.remote_session;
  if (remoteSession?.status === "uncertain") {
    return true;
  }
  if (status?.state === "waiting" && status?.detail === "need_access_code") {
    for (let i = events.length - 1; i >= 0; i -= 1) {
      const ev = events[i];
      if (ev?.event_type === "status_changed" || ev?.event_type === "remote_session_changed") {
        const text = JSON.stringify(ev.payload || {}).toLowerCase();
        if (
          text.includes("invalidat") ||
          text.includes("replaced") ||
          text.includes("generation_mismatch") ||
          text.includes("expired") ||
          text.includes("失效") ||
          text.includes("顶替")
        ) {
          return true;
        }
        break;
      }
    }
  }
  return false;
}

/**
 * Extract candidate project context IDs from timeline events if candidate mode is still active.
 */
export function extractCandidateContextSources(events = []) {
  let active = false;
  let candidates = [];
  for (const ev of events) {
    if (ev?.event_type === "ticket_created") {
      active = Boolean(ev.payload?.candidate_identification_mode);
      candidates = Array.isArray(ev.payload?.candidate_context_sources)
        ? ev.payload.candidate_context_sources.map(String)
        : [];
    } else if (ev?.event_type === "context_selection_confirmed") {
      active = false;
    }
  }
  return active ? candidates : [];
}

/**
 * Resolve which interactive control cards MUST be displayed according to authoritative server state.
 * Unknown write actions ALWAYS trigger a hard blocker banner that cannot be dismissed as skippable.
 */
export function resolveInteractivePanels(detail, events = []) {
  const ticket = detail?.ticket || null;
  const status = ticket?.status || null;
  const unknownActions = getUnreconciledUnknownActions(detail);
  const pendingApprovals = getPendingApprovalActions(detail);
  const sessionInvalidated = isSessionInvalidated(detail, events);
  const blockedByUnknown = unknownActions.length > 0;

  let activePanel = null;
  if (status?.state === "waiting") {
    switch (status.detail) {
      case "need_approval":
        activePanel = "approval";
        break;
      case "need_access_code":
        activePanel = "access_code";
        break;
      case "need_context_selection":
        activePanel = "context_selection";
        break;
      case "budget_top_up":
        activePanel = "budget_top_up";
        break;
      case "human_takeover":
        activePanel = "human_takeover";
        break;
      case "need_info":
        activePanel = "need_info";
        break;
      default:
        activePanel = "need_info";
        break;
    }
  } else if (status?.state === "closed") {
    activePanel = "human_confirm";
  } else if (pendingApprovals.length > 0) {
    activePanel = "approval";
  } else if (sessionInvalidated) {
    activePanel = "access_code";
  }

  return {
    blockedByUnknown,
    unknownActions,
    pendingApprovals,
    activePanel,
    sessionInvalidated,
    isClosed: status?.state === "closed",
    isTakeover: isHumanTakeover(detail),
  };
}

/**
 * Format integer micro-USD into "$0.0000" using integer math to avoid float drift.
 */
export function formatMicroUsd(micros) {
  const num = Number(micros);
  if (!Number.isFinite(num) || num <= 0) {
    return "$0.0000";
  }
  const rounded = Math.round(num);
  const dollars = Math.floor(rounded / 1_000_000);
  const remainder = rounded % 1_000_000;
  // Convert remainder micros (0..999999) to 4 decimal places (ten-thousandths of a dollar)
  const scaled = Math.round(remainder / 100);
  if (scaled >= 10_000) {
    return `$${dollars + 1}.0000`;
  }
  return `$${dollars}.${String(scaled).padStart(4, "0")}`;
}

export function formatDurationMs(ms) {
  const num = Number(ms);
  if (!Number.isFinite(num) || num <= 0) {
    return "0s";
  }
  if (num < 1000) {
    return `${Math.round(num)}ms`;
  }
  const totalSecs = num / 1000;
  if (totalSecs < 60) {
    return `${totalSecs.toFixed(1)}s`;
  }
  const mins = Math.floor(totalSecs / 60);
  const remSecs = Math.round(totalSecs % 60);
  return `${mins}m ${remSecs}s`;
}

export function formatByteSize(bytes) {
  const num = Number(bytes);
  if (!Number.isFinite(num) || num <= 0) {
    return "0 B";
  }
  if (num < 1024) {
    return `${Math.round(num)} B`;
  }
  if (num < 1024 * 1024) {
    return `${(num / 1024).toFixed(1)} KB`;
  }
  return `${(num / (1024 * 1024)).toFixed(2)} MB`;
}

export function formatTimestamp(iso) {
  if (!iso) {
    return "-";
  }
  const date = new Date(iso);
  if (Number.isNaN(date.getTime())) {
    return String(iso);
  }
  const pad = (n) => String(n).padStart(2, "0");
  return `${pad(date.getMonth() + 1)}-${pad(date.getDate())} ${pad(date.getHours())}:${pad(date.getMinutes())}:${pad(date.getSeconds())}`;
}

/**
 * Validate an image file before upload against MIME whitelist and server byte cap.
 */
export function validateAttachmentFile(file, capabilities = DEFAULT_CAPABILITIES) {
  if (!file) {
    return { ok: false, reason: "未选择文件" };
  }
  const mime = String(file.type || "").split(";")[0].trim().toLowerCase();
  if (!ALLOWED_IMAGE_MIME_TYPES.includes(mime)) {
    return {
      ok: false,
      reason: `不支持的图片类型：${file.type || "未知"}（仅支持 PNG / JPEG / WebP / GIF）`,
    };
  }
  const size = Number(file.size || 0);
  if (size <= 0) {
    return { ok: false, reason: "图片内容为空" };
  }
  const maxBytes = Number(capabilities?.max_attachment_bytes || DEFAULT_CAPABILITIES.max_attachment_bytes);
  if (size > maxBytes) {
    return {
      ok: false,
      reason: `图片大小 ${formatByteSize(size)} 超过上限 ${formatByteSize(maxBytes)}`,
    };
  }
  return { ok: true, mime };
}

/**
 * Recursively scrub sensitive keys from any object before rendering or debugging.
 */
export function redactSensitiveFields(value) {
  if (Array.isArray(value)) {
    return value.map((item) => redactSensitiveFields(item));
  }
  if (value && typeof value === "object") {
    const out = {};
    for (const [key, val] of Object.entries(value)) {
      if (SENSITIVE_KEY_SET.has(key.toLowerCase()) && val !== null && val !== undefined) {
        out[key] = "[REDACTED]";
      } else {
        out[key] = redactSensitiveFields(val);
      }
    }
    return out;
  }
  return value;
}

/**
 * Produce a safe plain-text summary for a TicketEvent suitable for textContent rendering.
 */
export function summarizeEvent(ev) {
  if (!ev || typeof ev !== "object") {
    return "";
  }
  const payload = redactSensitiveFields(ev.payload || {});
  switch (ev.event_type) {
    case "ticket_created": {
      const prompt = String(payload.initial_prompt || "").trim();
      const attCount = Array.isArray(payload.attachments) ? payload.attachments.length : 0;
      return attCount > 0 ? `${prompt}（附 ${attCount} 张图片）` : prompt;
    }
    case "user_message": {
      const text = String(payload.text || "").trim();
      const attCount = Array.isArray(payload.attachments) ? payload.attachments.length : 0;
      if (text && attCount > 0) {
        return `${text}（附 ${attCount} 张图片）`;
      }
      if (attCount > 0) {
        return `补充上传了 ${attCount} 张图片`;
      }
      return text;
    }
    case "assistant_message": {
      const text = String(payload.text || "").trim();
      const calls = Array.isArray(payload.tool_calls) ? payload.tool_calls : [];
      if (text && calls.length > 0) {
        const names = calls.map((c) => c.name).join(", ");
        return `${text}\n调用工具：${names}`;
      }
      if (text) {
        return text;
      }
      if (calls.length > 0) {
        return calls
          .map((c) => {
            const promptArg = c.arguments?.prompt || c.arguments?.question || c.arguments?.summary;
            return promptArg ? `调用 ${c.name}：${String(promptArg)}` : `调用工具：${c.name}`;
          })
          .join("\n");
      }
      return `模型响应完成（${String(payload.finish_reason || "stop")}）`;
    }
    case "tool_result": {
      const resp = payload.response || {};
      const name = String(resp.name || "tool");
      const statusText = resp.is_error ? "失败" : "成功";
      const summary =
        resp.output?.summary ||
        resp.output?.message ||
        resp.output?.error ||
        (typeof resp.output === "string" ? resp.output : "");
      return summary ? `工具 ${name}（${statusText}）：${String(summary)}` : `工具 ${name}（${statusText}）`;
    }
    case "status_changed": {
      const toInfo = describeTicketStatus(payload.to);
      const reason = payload.reason ? ` — ${String(payload.reason)}` : "";
      return `状态变更为「${toInfo.label}」${reason}`;
    }
    case "action_planned":
      return `规划动作 ${String(payload.remote_request?.tool_name || payload.action_id || "")}：${String(payload.summary || "")}`;
    case "action_state_changed": {
      const toMeta = describeActionStatus(payload.to);
      const reason = payload.reason ? `（${String(payload.reason)}）` : "";
      return `动作 ${String(payload.action_id || "")} → ${toMeta.label}${reason}`;
    }
    case "model_switched": {
      const effort = payload.reasoning_effort ? ` / 档位 ${String(payload.reasoning_effort)}` : "";
      return `切换模型至 ${String(payload.profile_id || "")}${effort}`;
    }
    case "context_selection_confirmed": {
      const sources = Array.isArray(payload.selected_context_sources)
        ? payload.selected_context_sources.join(", ")
        : "";
      return `已确认项目背景：${sources || "无"}`;
    }
    case "round_topped_up":
      return "已批准单轮预算续杯，恢复执行";
    case "human_confirmation_recorded": {
      const conf = describeHumanConfirmation(payload.confirmation);
      const note = payload.note ? ` — ${String(payload.note)}` : "";
      return `${conf.label}${note}`;
    }
    case "remote_session_changed": {
      const st = describeRemoteSessionStatus(payload.status || payload.to);
      const detail = payload.reason || payload.detail || "";
      return detail ? `远端会话：${st.label}（${String(detail)}）` : `远端会话：${st.label}`;
    }
    case "approval_recorded":
      return `已签发一次性审批（动作 ${String(payload.action_id || "")}）`;
    case "approval_consumed":
      return `一次性审批已消费执行（动作 ${String(payload.action_id || "")}）`;
    case "approval_rejected":
      return `审批已拒绝（动作 ${String(payload.action_id || "")}）：${String(payload.reason || "")}`;
    case "circuit_breaker_triggered":
      return `触发熔断保护：${String(payload.reason || JSON.stringify(payload))}`;
    default:
      return typeof payload === "string" ? payload : JSON.stringify(payload);
  }
}

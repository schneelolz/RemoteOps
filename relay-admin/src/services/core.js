import { reactive, nextTick } from "vue";
import {
  state,
  relayInfo,
  sessions,
  agents,
  auditLogs,
  recentEvents,
} from "./store.js";
import { invalidateMcpView, refreshMcpData, clearMcpSecret } from "./mcp.js";
import { invalidateToolsView, refreshToolsData } from "./tools.js";
import {
  t,
  locale,
  onLocaleChange,
  formatDateTime,
  formatUptimeDuration,
  translateBackendMessage,
} from "../i18n/index.js";
let navigation = { push: (_path) => {}, replace: (_path) => {} };
export function configureNavigation(router) {
  navigation = router;
}
function formatApiDate(value) {
  return formatDateTime(value);
}

function formatApiTime(value) {
  if (!value) return "-";
  const date = new Date(value);
  return Number.isNaN(date.getTime())
    ? String(value)
    : date.toLocaleTimeString(locale.value, { hour12: false });
}

function formatUptime(seconds) {
  return formatUptimeDuration(seconds);
}

function formatLeaseRemaining(value) {
  if (!value) return t("time.leaseUnconfigured");
  const expire = new Date(value).getTime();
  if (Number.isNaN(expire)) return String(value);
  const diff = Math.floor((expire - Date.now()) / 1000);
  if (diff <= 0) return t("time.leaseExpired");
  const m = Math.floor(diff / 60);
  const s = diff % 60;
  return t("time.leaseRemaining", {
    minutes: String(m).padStart(2, "0"),
    seconds: String(s).padStart(2, "0"),
  });
}

function isLeaseActive(value) {
  if (!value) return false;
  const expire = new Date(value).getTime();
  if (Number.isNaN(expire)) return false;
  return expire > Date.now();
}

function formatMaskedUuid(uuid) {
  if (!uuid) return "-";
  const s = String(uuid);
  if (s.length <= 16) return s;
  return `${s.slice(0, 8)}...${s.slice(-4)}`;
}

function truncate(str, head = 8, tail = 6) {
  if (!str) return "-";
  if (str.length <= head + tail + 3) return str;
  return `${str.substring(0, head)}...${str.substring(str.length - tail)}`;
}

function permissionLabel(value) {
  const keys = {
    full_access: "common.permission.full_access",
    read_only: "common.permission.read_only",
    approval_required: "common.permission.approval_required",
    controller_approved: "common.permission.controller_approved",
  };
  return t(keys[value] || "common.permission.unknown");
}

function mcpControlModeLabel(value) {
  const keys = {
    full_access: "common.mcpControlMode.full_access",
    step_by_step: "common.mcpControlMode.step_by_step",
    read_only: "common.mcpControlMode.read_only",
    external_approval: "common.mcpControlMode.external_approval",
    expired: "common.mcpControlMode.expired",
  };
  return t(keys[value] || "common.mcpControlMode.unknown");
}

/** @param {string} scope @param {string[]} keys @returns {{ key: string; label: string }[]} */
function makeColumnDefinitions(scope, keys) {
  return keys.map((key) => ({
    key,
    get label() {
      return t(`columns.${scope}.${key}`);
    },
  }));
}

const sessionColumnDefinitions = makeColumnDefinitions("sessions", [
  "connectionStatus",
  "agentHostname",
  "agentMacAddress",
  "controller",
  "controllerMacAddress",
  "controlMode",
  "lastHeartbeat",
  "sessionId",
  "agentId",
  "humanController",
  "ownerUuid",
  "connectTime",
  "activity",
]);

const agentColumnDefinitions = makeColumnDefinitions("agents", [
  "connectionStatus",
  "hostname",
  "macAddress",
  "controlCode",
  "session",
  "lastHeartbeat",
  "controlMode",
  "ready",
  "agentId",
  "os",
  "lease",
  "paired",
]);

function toggleVisibleColumn(scope, key, checked) {
  const columns = state.visibleColumns[scope] || [];
  state.visibleColumns[scope] = checked
    ? [...new Set([...columns, key])]
    : columns.filter((column) => column !== key);
  try {
    localStorage.setItem(
      `remoteops-visible-columns-v2-${scope}`,
      JSON.stringify(state.visibleColumns[scope]),
    );
  } catch (_) {}
}

function restoreVisibleColumns() {
  for (const scope of ["sessions", "agents"]) {
    try {
      const stored = JSON.parse(
        localStorage.getItem(`remoteops-visible-columns-v2-${scope}`) || "null",
      );
      if (Array.isArray(stored) && stored.length > 0)
        state.visibleColumns[scope] = stored;
    } catch (_) {}
  }
}

async function apiFetch(path, options = {}) {
  const headers = { ...(options.headers || {}) };
  const config = {
    ...options,
    headers,
    credentials: "same-origin",
  };

  const response = await fetch(path, config);
  if (!response.ok) {
    let message = `HTTP ${response.status}`;
    try {
      const body = await response.json();
      message = body.error || body.message || message;
    } catch (_) {}
    throw new Error(translateBackendMessage(message));
  }

  const contentType = response.headers.get("content-type") || "";
  if (!contentType.includes("application/json")) {
    return null;
  }
  return response.json();
}

function normalizeConnectionState(value) {
  if (value === "online" || value === "reconnecting") return value;
  return "offline";
}

function matchesControllerTypeFilter(session, filterType) {
  if (filterType === "ALL") return true;
  const types = Array.isArray(session.controllerTypes)
    ? session.controllerTypes
    : session.controllerType && session.controllerType !== "None"
      ? session.controllerType
          .split("+")
          .map((item) => item.trim())
          .filter(Boolean)
      : [];
  if (filterType === "None") {
    return types.length === 0;
  }
  return types.includes(filterType);
}

function applyApiData(overview, identity, rawAgents, rawSessions, rawAudit) {
  relayInfo.address = state.demoMode
    ? "relay-prod-ap-east-1"
    : String(window.location.hostname || "127.0.0.1");
  relayInfo.host = state.demoMode
    ? "relay.internal.remoteops:18081"
    : String(window.location.host || "127.0.0.1");
  relayInfo.ownerUuid = String(
    String(identity?.owner_id || overview?.owner_id || ""),
  );
  relayInfo.allowLegacyToken =
    typeof identity?.allow_legacy_token === "boolean"
      ? identity.allow_legacy_token
      : null;
  relayInfo.aiTokenConfigured = Boolean(identity?.ai_token_configured);
  relayInfo.aiTokenFingerprint = String(
    String(identity?.ai_token_fingerprint || ""),
  );
  relayInfo.humanTokenConfigured = Boolean(identity?.human_token_configured);
  relayInfo.version = String(String(overview?.version || "-"));
  relayInfo.uptimeSeconds = overview?.uptime_seconds || 0;
  relayInfo.uptime = formatUptime(overview?.uptime_seconds || 0);
  relayInfo.onlineAgents = overview?.online_agents ?? 0;
  relayInfo.activeSessions = overview?.active_sessions ?? 0;
  relayInfo.connectedControllers = overview?.connected_controllers ?? 0;
  relayInfo.pendingApprovals = overview?.pending_approvals ?? 0;
  relayInfo.inFlightRequests = overview?.in_flight_requests ?? 0;

  const agentById = new Map(
    (rawAgents || []).map((agent) => [String(agent.agent_instance_id), agent]),
  );

  agents.splice(
    0,
    agents.length,
    ...(rawAgents || []).map((agent) => ({
      id: String(String(agent.agent_instance_id)),
      hostname: String(agent.hostname || "-"),
      macAddress: String(agent.mac_address || "-"),
      os: String(agent.operating_system || "-"),
      status: normalizeConnectionState(agent.state),
      sessionId: agent.session_id ? String(String(agent.session_id)) : "None",
      codeStatus: agent.pairing_code_configured
        ? t("agents.codeConfigured")
        : t("agents.codeUnconfigured"),
      codeConfigured: Boolean(agent.pairing_code_configured),
      lease: formatApiDate(agent.lease_expires_at),
      leaseExpiresAt: agent.lease_expires_at || "",
      heartbeat: formatApiDate(agent.last_seen),
      lastSeenRaw: agent.last_seen || "",
      everPaired: Boolean(agent.ever_paired),
      ready: Boolean(agent.ready),
      permissionMode: agent.permission_mode,
      permissionLabel: String(permissionLabel(agent.permission_mode)),
      mcpControlMode: agent.mcp_control_mode || null,
      mcpControlLabel: String(mcpControlModeLabel(agent.mcp_control_mode)),
      supportsAgentShutdown: Boolean(agent.supports_agent_shutdown),
      generation: agent.connection_generation || 0,
    })),
  );

  reconcileAgentSelection();
  sessions.splice(
    0,
    sessions.length,
    ...(rawSessions || []).map((session) => {
      const bindings = session.controller_bindings || [];
      const ai = bindings.find((binding) => binding.kind === "ai");
      const human = bindings.find((binding) => binding.kind === "human");
      const controllerTypes = [];
      if (ai) controllerTypes.push("AI (MCP)");
      if (human) controllerTypes.push("Human");
      const controllerNames = [];
      if (ai) {
        controllerNames.push(
          `AI (${String(ai.controller_instance_id).slice(0, 8)})`,
        );
      }
      if (human) {
        controllerNames.push(
          `Human (${String(human.controller_instance_id).slice(0, 8)})`,
        );
      }
      const sessionState = normalizeConnectionState(session.state);
      const agent = agentById.get(String(session.agent_instance_id));
      const permissionMode = session.permission_mode || "approval_required";
      return {
        id: String(String(session.session_id)),
        agentName: String(agent?.hostname || session.hostname || "Unknown"),
        agentMacAddress: String(
          agent?.mac_address || session.mac_address || "-",
        ),
        agentId: String(String(session.agent_instance_id)),
        agentStatus: sessionState,
        hostname: String(session.hostname || "-"),
        os: String(session.operating_system || "-"),
        role: String(session.role || "default"),
        controllerTypes,
        controllerType:
          controllerTypes.length > 0 ? controllerTypes.join(" + ") : "None",
        controllerName:
          controllerNames.length > 0 ? controllerNames.join(" / ") : "None",
        controllerHostname: String(
          ai?.hostname || ai?.controller_hostname || "-",
        ),
        controllerMacAddress: String(
          ai?.mac_address || ai?.controller_mac_address || "-",
        ),
        controllerInstanceId: String(
          String((ai || human)?.controller_instance_id || "-"),
        ),
        controllerInstanceIds: bindings
          .map((binding) =>
            String(binding?.controller_instance_id || "").trim(),
          )
          .filter(Boolean),
        controllerHostnames: bindings
          .map((binding) =>
            String(
              binding?.hostname || binding?.controller_hostname || "",
            ).trim(),
          )
          .filter(Boolean),
        humanController: String(
          human
            ? `Connected (${String(human.controller_instance_id).slice(0, 8)})`
            : "None",
        ),
        ownerUuid: String(
          session.owner_id ? String(session.owner_id) : relayInfo.ownerUuid,
        ),
        permissionMode,
        permissionLabel: String(permissionLabel(permissionMode)),
        relayPermissionLabel: String(permissionLabel(permissionMode)),
        mcpControlMode:
          session.mcp_control_mode || ai?.mcp_control_mode || null,
        mcpControlLabel: String(
          mcpControlModeLabel(session.mcp_control_mode || ai?.mcp_control_mode),
        ),
        supportsAgentShutdown: Boolean(agent?.supports_agent_shutdown),
        agentGeneration:
          agent?.connection_generation || session.connection_generation || 0,
        connectTime: formatApiDate(session.last_seen),
        lastHeartbeat: formatApiDate(session.last_seen),
        lastSeenRaw: session.last_seen || "",
        pendingApprovals: session.pending_approvals || 0,
        inflightRequests: session.in_flight_requests || 0,
        generation: session.connection_generation || 0,
        leaseExpire: formatApiDate(session.lease_expires_at),
        leaseExpiresAtRaw: session.lease_expires_at || "",
        isClosed: bindings.length === 0 && sessionState === "offline",
        status:
          bindings.length === 0
            ? sessionState === "online"
              ? "WAITING"
              : sessionState === "reconnecting"
                ? "DEGRADED"
                : "CLOSED"
            : sessionState === "online"
              ? "ACTIVE"
              : "DEGRADED",
      };
    }),
  );
  auditLogs.splice(
    0,
    auditLogs.length,
    ...(rawAudit || []).map((event) => {
      const rawSummary = String(event.summary || "-");
      return {
        id: event.id,
        time: formatApiDate(event.timestamp),
        timestampRaw: event.timestamp || "",
        operator: String(event.source || "admin_api"),
        action: String(String(event.action || "").toUpperCase()),
        target: String(event.target || "-"),
        result: event.success ? "SUCCESS" : "FAILED",
        ip: String(
          event.source && event.source.includes(".")
            ? event.source
            : "127.0.0.1",
        ),
        rawDetails: rawSummary,
        details: translateBackendMessage(rawSummary),
      };
    }),
  );

  recentEvents.splice(
    0,
    recentEvents.length,
    ...(rawAudit || []).slice(0, 5).map((event) => {
      const rawDesc = event.summary
        ? String(event.summary)
        : event.action
          ? String(event.action)
          : "";
      return {
        time: formatApiTime(event.timestamp),
        timestampRaw: event.timestamp || "",
        type: String(String(event.action || "SYSTEM").toUpperCase()),
        rawDesc,
        desc: rawDesc
          ? translateBackendMessage(rawDesc)
          : t("common.systemEvent"),
        badge: event.success ? "online" : "danger",
      };
    }),
  );
}

function refreshLocalizedCoreData() {
  if (relayInfo.uptime !== "-") {
    relayInfo.uptime = formatUptime(relayInfo.uptimeSeconds);
  }
  for (const agent of agents) {
    agent.codeStatus = agent.codeConfigured
      ? t("agents.codeConfigured")
      : t("agents.codeUnconfigured");
    if (agent.leaseExpiresAt) agent.lease = formatApiDate(agent.leaseExpiresAt);
    if (agent.lastSeenRaw) agent.heartbeat = formatApiDate(agent.lastSeenRaw);
    agent.permissionLabel = String(permissionLabel(agent.permissionMode));
    agent.mcpControlLabel = String(mcpControlModeLabel(agent.mcpControlMode));
  }
  for (const session of sessions) {
    session.permissionLabel = String(permissionLabel(session.permissionMode));
    session.relayPermissionLabel = String(
      permissionLabel(session.permissionMode),
    );
    session.mcpControlLabel = String(
      mcpControlModeLabel(session.mcpControlMode),
    );
    if (session.lastSeenRaw) {
      session.connectTime = formatApiDate(session.lastSeenRaw);
      session.lastHeartbeat = formatApiDate(session.lastSeenRaw);
    }
    if (session.leaseExpiresAtRaw) {
      session.leaseExpire = formatApiDate(session.leaseExpiresAtRaw);
    }
  }
  for (const item of auditLogs) {
    if (item.timestampRaw) item.time = formatApiDate(item.timestampRaw);
    if (item.rawDetails !== undefined) {
      item.details = translateBackendMessage(item.rawDetails);
    }
  }
  for (const item of recentEvents) {
    if (item.timestampRaw) item.time = formatApiTime(item.timestampRaw);
    item.desc = item.rawDesc
      ? translateBackendMessage(item.rawDesc)
      : t("common.systemEvent");
  }
}

onLocaleChange(refreshLocalizedCoreData);

async function refreshRealData() {
  state.api.loading = true;
  state.api.error = null;

  if (!state.api.baseUrl) {
    state.api.baseUrl = window.location.origin;
  }

  try {
    const [overview, identity, rawAgents, rawSessions, rawAudit] =
      await Promise.all([
        apiFetch("/api/admin/overview"),
        apiFetch("/api/admin/identity"),
        apiFetch("/api/admin/agents"),
        apiFetch("/api/admin/sessions"),
        apiFetch("/api/admin/audit?limit=200"),
      ]);
    applyApiData(overview, identity, rawAgents, rawSessions, rawAudit);
    state.api.connected = true;
    state.api.error = null;
  } catch (error) {
    state.api.connected = false;
    state.api.error = error.message;
    throw error;
  } finally {
    state.api.loading = false;
  }
}

function applyTheme() {
  const dark =
    state.theme === "dark" ||
    (state.theme === "system" &&
      window.matchMedia("(prefers-color-scheme: dark)").matches);
  document.documentElement.setAttribute("data-theme", dark ? "dark" : "light");
  document.documentElement.style.colorScheme = dark ? "dark" : "light";
}

function setTheme(value) {
  if (!["system", "light", "dark"].includes(value)) return;
  state.theme = value;
  try {
    localStorage.setItem("remoteops-theme", value);
  } catch (_) {}
  applyTheme();
}

function openSessionDrawer(sessionId) {
  const sess = sessions.find((s) => s.id === sessionId);
  if (!sess) return;
  state.activeDrawerAgent = null;
  state.activeDrawerSession = sess;
}

function openAgentDrawer(agentId) {
  const agent = agents.find((item) => item.id === agentId);
  if (!agent) return;
  if (agent.sessionId !== "None") {
    openSessionDrawer(agent.sessionId);
    return;
  }
  // Open dedicated Agent drawer if no active session
  state.activeDrawerSession = null;
  state.activeDrawerAgent = agent;
}

function closeDrawer() {
  state.activeDrawerSession = null;
  state.activeDrawerAgent = null;
}

/** @param {string} modalName @param {import("../console-types").ModalTarget|null} data */
function openModal(modalName, data = null) {
  if (state.shutdownBusy || state.toolCenter?.busy) return;
  clearMcpSecret();
  if (modalName === "shutdownAgent") {
    const agent = agents.find((item) => item.id === data?.id);
    if (
      !canShutdownAgent(agent) ||
      Number(agent.generation) !== Number(data.generation)
    ) {
      showToast(t("agents.connectionChangedToast"), "error");
      return;
    }
    data = { targets: [snapshotAgent(agent)], results: null };
  }
  state.activeModal = modalName;
  state.modalTargetData = data;
  state.stopInputText = "";
}

function closeModal() {
  if (state.shutdownBusy || state.toolCenter.busy) return;
  clearMcpSecret();
  const tc = state.toolCenter;
  const returning =
    tc.returnToDetails &&
    state.activeModal?.startsWith("toolCenter") &&
    tc.snapshot?.tools.some((tool) => tool.id === tc.selected);
  tc.returnToDetails = false;
  state.activeModal = returning ? "toolDetails" : null;
  state.modalTargetData = null;
  state.stopInputText = "";
}

async function confirmTerminateSession() {
  if (!state.modalTargetData?.id) return;
  const sessionId = state.modalTargetData.id;
  closeModal();
  try {
    if (!state.demoMode) {
      await apiFetch(
        `/api/admin/sessions/${encodeURIComponent(sessionId)}/close`,
        { method: "POST" },
      );
      await refreshRealData();
    } else {
      const session = sessions.find((item) => item.id === sessionId);
      if (session) {
        session.isClosed = true;
        session.status = "CLOSED";
        session.controllerTypes = [];
        session.controllerType = "None";
        session.controllerHostname = "-";
        session.controllerInstanceId = "-";
        session.humanController = "None";
        session.pendingApprovals = 0;
        session.inflightRequests = 0;
      }
    }
    showToast(
      t("sessions.closedToast", { id: truncate(sessionId, 6, 4) }),
      "success",
    );
    closeDrawer();
  } catch (error) {
    showToast(
      t("sessions.closeFailedToast", { error: error.message }),
      "error",
    );
  }
}

async function confirmEmergencyStop() {
  if (!state.modalTargetData?.id) return;
  const sessionId = state.modalTargetData.id;
  closeModal();
  try {
    if (!state.demoMode) {
      await apiFetch(
        `/api/admin/sessions/${encodeURIComponent(sessionId)}/emergency-stop`,
        { method: "POST" },
      );
    }
    showToast(
      t("sessions.emergencySentToast", { id: truncate(sessionId, 6, 4) }),
      "error",
    );
    closeDrawer();
    await refreshRealData();
  } catch (error) {
    showToast(
      t("sessions.emergencyFailedToast", { error: error.message }),
      "error",
    );
  }
}

function canShutdownAgent(agent) {
  return Boolean(
    agent &&
    agent.status === "online" &&
    agent.supportsAgentShutdown &&
    Number(agent.generation) > 0,
  );
}

function snapshotAgent(agent) {
  return {
    id: agent.id,
    generation: Number(agent.generation),
    hostname: agent.hostname,
  };
}

function reconcileAgentSelection() {
  for (const [id, generation] of state.selectedAgents) {
    const current = agents.find((agent) => agent.id === id);
    if (!canShutdownAgent(current) || Number(current.generation) !== generation)
      state.selectedAgents.delete(id);
  }
}

function filteredAgents() {
  const keyword = state.agentKeyword.trim().toLowerCase();
  return agents.filter(
    (agent) =>
      (state.agentStatus === "ALL" || agent.status === state.agentStatus) &&
      (!keyword ||
        [agent.hostname, agent.id, agent.os].some((value) =>
          String(value).toLowerCase().includes(keyword),
        )),
  );
}

function hasActiveSessionFilters() {
  return Boolean(
    String(state.filters.keyword || "").trim() ||
    state.filters.status !== "ALL" ||
    state.filters.controllerType !== "ALL" ||
    state.filters.permissionMode !== "ALL",
  );
}

function clearSessionFilters() {
  state.filters.keyword = "";
  state.filters.status = "ALL";
  state.filters.controllerType = "ALL";
  state.filters.permissionMode = "ALL";
}

function filteredSessions() {
  const keyword = String(state.filters.keyword || "")
    .trim()
    .toLowerCase();
  return sessions.filter((s) => {
    const matchesKeyword =
      !keyword ||
      [
        s.id,
        s.agentName,
        s.controllerHostname,
        s.controllerName,
        s.humanController,
        s.controllerInstanceId,
        ...(s.controllerInstanceIds || []),
        ...(s.controllerHostnames || []),
      ].some((value) =>
        String(value || "")
          .toLowerCase()
          .includes(keyword),
      );
    return (
      matchesKeyword &&
      (state.filters.status === "ALL" || s.status === state.filters.status) &&
      matchesControllerTypeFilter(s, state.filters.controllerType) &&
      (state.filters.permissionMode === "ALL" ||
        s.permissionMode === state.filters.permissionMode)
    );
  });
}

function hasBoundSessions() {
  return sessions.some((s) => {
    const hasBinding = Array.isArray(s.controllerTypes)
      ? s.controllerTypes.length > 0
      : Boolean(s.controllerType && s.controllerType !== "None");
    return hasBinding && (s.status === "ACTIVE" || s.status === "DEGRADED");
  });
}

function isControllerWaitingForPairing() {
  return relayInfo.connectedControllers > 0 && !hasBoundSessions();
}

function sessionEmptyState(considerFilters = true) {
  if (considerFilters && hasActiveSessionFilters()) {
    return {
      title: t("sessions.emptyFilteredTitle"),
      description: t("sessions.emptyFilteredDesc"),
      showClearFilters: true,
    };
  }
  if (isControllerWaitingForPairing()) {
    return {
      title: t("sessions.emptyWaitingTitle"),
      description: t("sessions.emptyWaitingDesc"),
      showClearFilters: false,
    };
  }
  return {
    title: t("sessions.emptyDefaultTitle"),
    description: t("sessions.emptyDefaultDesc"),
    showClearFilters: false,
  };
}

function selectAgent(id, checked) {
  const agent = agents.find((item) => item.id === id);
  if (checked && canShutdownAgent(agent))
    state.selectedAgents.set(id, Number(agent.generation));
  else state.selectedAgents.delete(id);
}

function selectVisibleAgents(checked) {
  filteredAgents()
    .filter(canShutdownAgent)
    .forEach((agent) => {
      if (checked) state.selectedAgents.set(agent.id, Number(agent.generation));
      else state.selectedAgents.delete(agent.id);
    });
}

function openAgentShutdown(all = false) {
  reconcileAgentSelection();
  const targets = agents
    .filter(
      (agent) =>
        canShutdownAgent(agent) && (all || state.selectedAgents.has(agent.id)),
    )
    .map(snapshotAgent);
  if (targets.length)
    openModal("shutdownAgents", { targets, results: null, all });
}

async function confirmShutdownAgent() {
  if (
    state.shutdownBusy ||
    !state.modalTargetData?.targets?.length ||
    state.modalTargetData.results
  )
    return;
  const data = state.modalTargetData;
  state.shutdownBusy = true;
  data.results = [];

  // 固定确认时的连接代次，逐个请求避免误关新连接或瞬间放大负载。
  try {
    for (const target of data.targets) {
      const current = agents.find((agent) => agent.id === target.id);
      try {
        if (
          !canShutdownAgent(current) ||
          Number(current.generation) !== target.generation
        )
          throw new Error(t("agents.shutdownStaleError"));
        if (!state.demoMode) {
          await apiFetch(
            `/api/admin/agents/${encodeURIComponent(target.id)}/shutdown`,
            {
              method: "POST",
              headers: { "Content-Type": "application/json" },
              body: JSON.stringify({
                agent_instance_id: target.id,
                connection_generation: target.generation,
              }),
            },
          );
        } else {
          current.status = "offline";
        }
        state.selectedAgents.delete(target.id);
        data.results.push({
          ...target,
          ok: true,
          message: t("agents.shutdownAccepted"),
        });
      } catch (error) {
        data.results.push({ ...target, ok: false, message: error.message });
      }
    }
    if (!state.demoMode) {
      try {
        await refreshRealData();
      } catch (error) {
        data.refreshError = error.message;
      }
    }
    reconcileAgentSelection();
  } finally {
    state.shutdownBusy = false;
  }
}

async function confirmPurgeClosedSessions() {
  const clearable = sessions.filter(
    (session) => session.isClosed && session.agentStatus === "offline",
  );
  if (clearable.length === 0) {
    closeModal();
    showToast(t("sessions.purgeEmptyToast"), "info");
    return;
  }

  closeModal();
  try {
    if (state.demoMode) {
      sessions.splice(
        0,
        sessions.length,
        ...sessions.filter((session) => !clearable.includes(session)),
      );
    } else {
      await apiFetch("/api/admin/sessions/closed/clear", { method: "POST" });
      await refreshRealData();
    }
    showToast(
      t("sessions.purgeSuccessToast", { count: clearable.length }),
      "success",
    );
  } catch (error) {
    showToast(
      t("sessions.purgeFailedToast", { error: error.message }),
      "error",
    );
  }
}

/** 生成 RFC 4122 v4 UUID，在非 HTTPS 内网环境下自动回退到 getRandomValues。 */
function randomUuid() {
  if (
    typeof crypto !== "undefined" &&
    typeof crypto.randomUUID === "function"
  ) {
    return crypto.randomUUID();
  }
  const bytes = new Uint8Array(16);
  crypto.getRandomValues(bytes);
  bytes[6] = (bytes[6] & 0x0f) | 0x40;
  bytes[8] = (bytes[8] & 0x3f) | 0x80;
  const hex = Array.from(bytes, (b) => b.toString(16).padStart(2, "0")).join(
    "",
  );
  return `${hex.slice(0, 8)}-${hex.slice(8, 12)}-${hex.slice(12, 16)}-${hex.slice(16, 20)}-${hex.slice(20)}`;
}

/** @type {import("../console-types").Toast[]} */
const toasts = reactive([]);

function showToast(message, type = "success") {
  const id = randomUuid();
  if (toasts.length >= 3) toasts.shift();
  toasts.push({ id, message, type });
  setTimeout(() => {
    const i = toasts.findIndex((t) => t.id === id);
    if (i >= 0) toasts.splice(i, 1);
  }, 4500);
}

async function copyToClipboard(text, label = t("common.content")) {
  try {
    await navigator.clipboard.writeText(String(text));
    showToast(t("common.copiedToast", { label }));
  } catch {
    showToast(t("common.copyFailedToast"), "error");
  }
}

function navigateTo(page) {
  void navigation.push(
    page === "tools" ? `/tools/${state.toolCenter.page}` : `/${page}`,
  );
}

function setAgentFilter(field, value) {
  if (["agentKeyword", "agentStatus"].includes(field)) state[field] = value;
}

async function refreshCurrent() {
  try {
    await refreshRealData();
    if (state.currentTab === "tools") await refreshToolsData();
    if (state.currentTab === "mcp") await refreshMcpData();
  } catch {
    showToast(t("common.readFailedToast"), "error");
  }
}

async function activatePage(page, section = "settings") {
  invalidateMcpView();
  invalidateToolsView();
  closeDrawer();
  state.currentTab = page;
  state.toolCenter.page = section;
  if (!state.isLoggedIn) return;
  if (page === "mcp") await refreshMcpData();
  if (page === "tools") await refreshToolsData();
}

async function restoreSession() {
  state.api.baseUrl = window.location.origin;
  try {
    const result = await apiFetch("/api/admin/session");
    if (!result.authenticated) return;
    state.adminUser = result.username || "";
    state.isLoggedIn = true;
    await refreshCurrent();
  } catch {
    state.api.connected = false;
  }
}

async function login(username, password) {
  const result = await apiFetch("/api/admin/login", {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ username, password }),
  });
  state.adminUser = result.username || username;
  state.isLoggedIn = true;
  await refreshCurrent();
}

async function logout() {
  invalidateMcpView(true);
  invalidateToolsView();
  closeDrawer();
  state.isLoggedIn = false;
  state.activeModal = null;
  state.modalTargetData = null;
  state.api.connected = false;
  state.api.token = "";
  try {
    await apiFetch("/api/admin/logout", { method: "POST" });
  } catch {}
  void navigation.replace("/overview");
}

async function changePassword(
  current_password,
  new_password,
  confirm_password,
) {
  await apiFetch("/api/admin/password", {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ current_password, new_password, confirm_password }),
  });
  invalidateMcpView(true);
  invalidateToolsView();
  closeDrawer();
  state.isLoggedIn = false;
  state.activeModal = null;
  state.modalTargetData = null;
  state.api.connected = false;
  showToast(t("settings.changedToast"));
}

export {
  formatApiDate,
  formatApiTime,
  formatUptime,
  formatLeaseRemaining,
  isLeaseActive,
  formatMaskedUuid,
  truncate,
  permissionLabel,
  mcpControlModeLabel,
  sessionColumnDefinitions,
  agentColumnDefinitions,
  toggleVisibleColumn,
  restoreVisibleColumns,
  apiFetch,
  applyApiData,
  refreshRealData,
  applyTheme,
  setTheme,
  openSessionDrawer,
  openAgentDrawer,
  closeDrawer,
  openModal,
  closeModal,
  confirmTerminateSession,
  confirmEmergencyStop,
  canShutdownAgent,
  snapshotAgent,
  reconcileAgentSelection,
  filteredAgents,
  hasActiveSessionFilters,
  clearSessionFilters,
  filteredSessions,
  hasBoundSessions,
  isControllerWaitingForPairing,
  sessionEmptyState,
  selectAgent,
  selectVisibleAgents,
  openAgentShutdown,
  confirmShutdownAgent,
  confirmPurgeClosedSessions,
  toasts,
  randomUuid,
  showToast,
  copyToClipboard,
  navigateTo,
  setAgentFilter,
  refreshCurrent,
  activatePage,
  restoreSession,
  login,
  logout,
  changePassword,
};

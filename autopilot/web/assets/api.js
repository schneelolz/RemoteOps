// Lightweight REST API client for RemoteOps Autopilot /api/v1/* endpoints.
// Security guarantees:
// - Bearer token is ALWAYS sent via Authorization header, NEVER in URL query parameters.
// - Any HTTP 401 response immediately invokes `onUnauthorized` so the UI clears sessionStorage.

export class ApiError extends Error {
  constructor(status, code, message) {
    super(message || `HTTP ${status}`);
    this.name = "ApiError";
    this.status = status;
    this.code = code || "api_error";
  }
}

export function createApiClient({
  baseUrl = "",
  getToken,
  onUnauthorized,
  fetchImpl = globalThis.fetch,
} = {}) {
  const normalizedBase = String(baseUrl || "").replace(/\/+$/, "");

  function resolveUrl(path) {
    return `${normalizedBase}${path}`;
  }

  function buildAuthHeaders(extra = {}) {
    const headers = new Headers(extra);
    const token = typeof getToken === "function" ? String(getToken() || "").trim() : "";
    if (token) {
      headers.set("Authorization", `Bearer ${token}`);
    }
    return headers;
  }

  async function request(path, { method = "GET", headers = {}, body, auth = true, signal } = {}) {
    const finalHeaders = auth ? buildAuthHeaders(headers) : new Headers(headers);
    const init = {
      method,
      headers: finalHeaders,
      signal,
    };
    if (body !== undefined) {
      init.body = body;
    }

    const response = await fetchImpl(resolveUrl(path), init);
    if (response.status === 401) {
      if (typeof onUnauthorized === "function") {
        onUnauthorized();
      }
      let message = "认证令牌无效或已过期，请重新输入 Bearer Token";
      try {
        const errJson = await response.json();
        if (errJson?.message) {
          message = String(errJson.message);
        }
      } catch {
        // Ignore body parse failure on 401
      }
      throw new ApiError(401, "unauthorized", message);
    }

    if (!response.ok) {
      let code = "http_error";
      let message = `请求失败（HTTP ${response.status}）`;
      try {
        const errJson = await response.json();
        if (errJson?.error) {
          code = String(errJson.error);
        }
        if (errJson?.message) {
          message = String(errJson.message);
        }
      } catch {
        // Ignore non-JSON error body
      }
      throw new ApiError(response.status, code, message);
    }

    if (response.status === 204) {
      return null;
    }
    return response.json();
  }

  function requestJson(path, method, payload, options = {}) {
    return request(path, {
      ...options,
      method,
      headers: {
        "Content-Type": "application/json",
        ...(options.headers || {}),
      },
      body: payload === undefined ? undefined : JSON.stringify(payload),
    });
  }

  return {
    getHealthz(options) {
      return request("/healthz", { ...options, auth: false });
    },

    getCapabilities(options) {
      return request("/api/v1/capabilities", options);
    },

    listModels(options) {
      return request("/api/v1/models", options);
    },

    listContexts(options) {
      return request("/api/v1/contexts", options);
    },

    listNotificationChannels(options) {
      return request("/api/v1/notification-channels", options);
    },

    uploadAttachment(binaryBody, contentType, options = {}) {
      return request("/api/v1/attachments", {
        ...options,
        method: "POST",
        headers: {
          "Content-Type": contentType,
          ...(options.headers || {}),
        },
        body: binaryBody,
      });
    },

    createTicket(payload, options) {
      return requestJson("/api/v1/tickets", "POST", payload, options);
    },

    listTickets({ status = "all", limit = 20, cursor = null } = {}, options) {
      const params = new URLSearchParams();
      if (status && status !== "all") {
        params.set("status", status);
      }
      if (limit) {
        params.set("limit", String(limit));
      }
      if (cursor) {
        params.set("cursor", cursor);
      }
      const qs = params.toString();
      return request(qs ? `/api/v1/tickets?${qs}` : "/api/v1/tickets", options);
    },

    getTicketDetail(ticketId, options) {
      return request(`/api/v1/tickets/${encodeURIComponent(ticketId)}`, options);
    },

    getTicketNotifications(ticketId, options) {
      return request(`/api/v1/tickets/${encodeURIComponent(ticketId)}/notifications`, options);
    },

    updateTicketNotifications(ticketId, payload, options) {
      return requestJson(
        `/api/v1/tickets/${encodeURIComponent(ticketId)}/notifications`,
        "PATCH",
        payload,
        options,
      );
    },

    submitReply(ticketId, payload, options) {
      return requestJson(
        `/api/v1/tickets/${encodeURIComponent(ticketId)}/reply`,
        "POST",
        payload,
        options,
      );
    },

    submitAccessCode(ticketId, accessCode, options) {
      return requestJson(
        `/api/v1/tickets/${encodeURIComponent(ticketId)}/access-code`,
        "POST",
        { access_code: accessCode },
        options,
      );
    },

    switchModel(ticketId, payload, options) {
      return requestJson(
        `/api/v1/tickets/${encodeURIComponent(ticketId)}/model`,
        "POST",
        payload,
        options,
      );
    },

    topUp(ticketId, options) {
      return requestJson(
        `/api/v1/tickets/${encodeURIComponent(ticketId)}/top-up`,
        "POST",
        {},
        options,
      );
    },

    confirmContext(ticketId, selectedContextSources, options) {
      return requestJson(
        `/api/v1/tickets/${encodeURIComponent(ticketId)}/context`,
        "POST",
        { selected_context_sources: selectedContextSources },
        options,
      );
    },

    approveAction(ticketId, actionId, payload, options) {
      return requestJson(
        `/api/v1/tickets/${encodeURIComponent(ticketId)}/approvals/${encodeURIComponent(actionId)}/approve`,
        "POST",
        payload,
        options,
      );
    },

    rejectAction(ticketId, actionId, reason, options) {
      const payload = reason ? { reason } : {};
      return requestJson(
        `/api/v1/tickets/${encodeURIComponent(ticketId)}/approvals/${encodeURIComponent(actionId)}/reject`,
        "POST",
        payload,
        options,
      );
    },

    reconcileAction(ticketId, actionId, payload, options) {
      return requestJson(
        `/api/v1/tickets/${encodeURIComponent(ticketId)}/actions/${encodeURIComponent(actionId)}/reconcile`,
        "POST",
        payload,
        options,
      );
    },

    takeover(ticketId, reason, options) {
      const payload = reason ? { reason } : {};
      return requestJson(
        `/api/v1/tickets/${encodeURIComponent(ticketId)}/takeover`,
        "POST",
        payload,
        options,
      );
    },

    resume(ticketId, summary, options) {
      const payload = summary ? { summary } : {};
      return requestJson(
        `/api/v1/tickets/${encodeURIComponent(ticketId)}/resume`,
        "POST",
        payload,
        options,
      );
    },

    emergencyStop(ticketId, reason, options) {
      const payload = reason ? { reason } : {};
      return requestJson(
        `/api/v1/tickets/${encodeURIComponent(ticketId)}/emergency-stop`,
        "POST",
        payload,
        options,
      );
    },

    confirmTicket(ticketId, confirmation, note, options) {
      const payload = note ? { confirmation, note } : { confirmation };
      return requestJson(
        `/api/v1/tickets/${encodeURIComponent(ticketId)}/confirm`,
        "POST",
        payload,
        options,
      );
    },

    buildEventsUrl(ticketId) {
      return resolveUrl(`/api/v1/tickets/${encodeURIComponent(ticketId)}/events`);
    },
  };
}

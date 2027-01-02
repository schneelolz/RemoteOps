import test from "node:test";
import assert from "node:assert/strict";
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

import { createSseParser, connectTicketEventStream } from "../assets/sse.js";
import { ApiError, createApiClient } from "../assets/api.js";
import {
  describeRemoteSessionStatus,
  describeTicketStatus,
  extractCandidateContextSources,
  formatMicroUsd,
  getPendingApprovalActions,
  getSafePermissionLevels,
  getSucceededReadonlyActions,
  getUnreconciledUnknownActions,
  hasUnreconciledUnknownAction,
  isHumanTakeover,
  isSessionInvalidated,
  redactSensitiveFields,
  resolveInteractivePanels,
  summarizeEvent,
  validateAttachmentFile,
} from "../assets/state.js";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const WEB_ROOT = path.resolve(__dirname, "..");

// ============================================================================
// 1. SSE Parser: chunk splits, UTF-8 multi-byte boundaries, multi-line data,
//    comment heartbeats, Last-Event-ID tracking
// ============================================================================

test("SSE parser handles arbitrary byte splits, UTF-8 boundaries, multi-line data, and heartbeats", () => {
  const frames = [];
  const parser = createSseParser((frame) => frames.push(frame));

  const encoder = new TextEncoder();
  const rawPayload = [
    ": keep-alive",
    "",
    "id: 11",
    "event: assistant_message",
    'data: {"text":"第一行中文诊断日志',
    'data: 第二行补充：设备正常"}',
    "",
    ": heartbeat-2",
    "id: 12\r\nevent: status_changed\r\ndata: {\"state\":\"waiting\"}\r\n\r\n",
  ].join("\n");

  const bytes = encoder.encode(rawPayload);
  // Feed 2 bytes at a time to intentionally split 3-byte UTF-8 Chinese chars and CRLF boundaries
  for (let i = 0; i < bytes.length; i += 2) {
    parser.feed(bytes.slice(i, i + 2));
  }
  parser.flush();

  assert.equal(frames.length, 2);
  assert.equal(frames[0].id, "11");
  assert.equal(frames[0].event, "assistant_message");
  assert.equal(frames[0].data, '{"text":"第一行中文诊断日志\n第二行补充：设备正常"}');
  assert.equal(frames[1].id, "12");
  assert.equal(frames[1].event, "status_changed");
  assert.equal(frames[1].data, '{"state":"waiting"}');
  assert.equal(parser.getLastEventId(), "12");
});

// ============================================================================
// 2. SSE Stream: Bearer header (no query token), Last-Event-ID reconnect,
//    exponential backoff, full-detail sync hook, 401 stop, AbortController
// ============================================================================

function makeStreamResponse(chunks, status = 200) {
  const encoder = new TextEncoder();
  let idx = 0;
  const body = new ReadableStream({
    pull(controller) {
      if (idx < chunks.length) {
        const piece = chunks[idx++];
        if (piece instanceof Error) {
          controller.error(piece);
          return;
        }
        controller.enqueue(typeof piece === "string" ? encoder.encode(piece) : piece);
      } else {
        controller.close();
      }
    },
  });
  return {
    ok: status >= 200 && status < 300,
    status,
    body,
  };
}

test("SSE stream sends Bearer + Last-Event-ID headers, triggers reconnect sync, and never leaks token in URL", async () => {
  const token = "a".repeat(24);
  const capturedRequests = [];
  const receivedFrames = [];
  let reconnectSyncCount = 0;
  let callIndex = 0;

  const fetchMock = async (url, init) => {
    const hdrs = new Headers(init.headers);
    capturedRequests.push({
      url: String(url),
      auth: hdrs.get("Authorization"),
      lastEventId: hdrs.get("Last-Event-ID"),
    });
    callIndex += 1;
    if (callIndex === 1) {
      return makeStreamResponse([
        'id: 5\nevent: status_changed\ndata: {"seq":5}\n\n',
        new Error("simulated network drop"),
      ]);
    }
    return makeStreamResponse(['id: 6\nevent: status_changed\ndata: {"seq":6}\n\n']);
  };

  let allowReconnect = true;
  const stream = connectTicketEventStream({
    url: "/api/v1/tickets/tkt-demo/events",
    getToken: () => token,
    fetchImpl: fetchMock,
    backoffSchedule: [5, 10],
    shouldReconnect: () => allowReconnect,
    onReconnectSync: async () => {
      reconnectSyncCount += 1;
    },
    onEvent: (frame) => {
      receivedFrames.push(frame);
      if (frame.id === "6") {
        allowReconnect = false;
      }
    },
  });

  await stream.done;

  assert.equal(capturedRequests.length, 2);
  assert.equal(capturedRequests[0].url, "/api/v1/tickets/tkt-demo/events");
  assert.ok(!capturedRequests[0].url.includes(token));
  assert.equal(capturedRequests[0].auth, `Bearer ${token}`);
  assert.equal(capturedRequests[0].lastEventId, null);

  assert.equal(capturedRequests[1].auth, `Bearer ${token}`);
  assert.equal(capturedRequests[1].lastEventId, "5");
  assert.equal(reconnectSyncCount, 1);
  assert.deepEqual(
    receivedFrames.map((f) => f.id),
    ["5", "6"],
  );
  assert.equal(stream.getLastEventId(), "6");
});

test("SSE stream stops immediately on 401 and invokes onUnauthorized without retrying", async () => {
  let unauthorizedCount = 0;
  let fetchCount = 0;
  const stream = connectTicketEventStream({
    url: "/api/v1/tickets/tkt-401/events",
    getToken: () => "b".repeat(24),
    backoffSchedule: [5],
    fetchImpl: async () => {
      fetchCount += 1;
      return { ok: false, status: 401, body: null };
    },
    onUnauthorized: () => {
      unauthorizedCount += 1;
    },
  });

  await stream.done;
  assert.equal(fetchCount, 1);
  assert.equal(unauthorizedCount, 1);
});

test("SSE stream aborts cleanly via AbortController / close()", async () => {
  let aborted = false;
  const stream = connectTicketEventStream({
    url: "/api/v1/tickets/tkt-abort/events",
    getToken: () => "c".repeat(24),
    fetchImpl: (_url, init) =>
      new Promise((_resolve, reject) => {
        init.signal.addEventListener("abort", () => {
          aborted = true;
          reject(new Error("aborted"));
        });
      }),
  });

  stream.close();
  await stream.done;
  assert.equal(aborted, true);
});

// ============================================================================
// 3. API Client: Bearer Header, zero URL token, 401 callback, key endpoints
// ============================================================================

test("API client sends Authorization Bearer header, never puts token in URL, and handles 401", async () => {
  const token = "d".repeat(24);
  const calls = [];
  let unauthorizedTriggered = 0;

  const client = createApiClient({
    baseUrl: "http://127.0.0.1:8787",
    getToken: () => token,
    onUnauthorized: () => {
      unauthorizedTriggered += 1;
    },
    fetchImpl: async (url, init) => {
      const headers = new Headers(init.headers);
      calls.push({
        url: String(url),
        method: init.method,
        auth: headers.get("Authorization"),
        contentType: headers.get("Content-Type"),
        body: init.body,
      });
      if (String(url).endsWith("/models")) {
        return {
          ok: false,
          status: 401,
          json: async () => ({ error: "unauthorized", message: "token expired" }),
        };
      }
      return {
        ok: true,
        status: 200,
        json: async () => ({ ok: true }),
      };
    },
  });

  await client.getCapabilities();
  assert.equal(calls[0].url, "http://127.0.0.1:8787/api/v1/capabilities");
  assert.ok(!calls[0].url.includes(token));
  assert.equal(calls[0].auth, `Bearer ${token}`);

  await client.approveAction("tkt-1", "act-9", {
    basis: "single_approval",
    expected_fingerprint: "fp-123",
    expected_session_id: "sess-1",
    expected_session_generation: 2,
  });
  assert.equal(calls[1].url, "http://127.0.0.1:8787/api/v1/tickets/tkt-1/approvals/act-9/approve");
  const approveBody = JSON.parse(calls[1].body);
  assert.equal(approveBody.expected_fingerprint, "fp-123");
  assert.equal(approveBody.expected_session_id, "sess-1");
  assert.equal(approveBody.expected_session_generation, 2);

  await assert.rejects(
    () => client.listModels(),
    (err) => err instanceof ApiError && err.status === 401,
  );
  assert.equal(unauthorizedTriggered, 1);
});

// ============================================================================
// 4. State Helpers & Strong Safety Gates
// ============================================================================

test("State helpers map all waiting reasons, enforce Unknown write blocker, and never expose full_access", () => {
  const waitingReasons = [
    "need_info",
    "need_access_code",
    "need_approval",
    "need_context_selection",
    "budget_top_up",
    "human_takeover",
  ];
  for (const reason of waitingReasons) {
    const info = describeTicketStatus({ state: "waiting", detail: reason });
    assert.equal(info.group, "waiting");
    assert.ok(info.label.length > 0);
  }

  // Permission levels must strictly exclude full_access even if misconfigured
  assert.deepEqual(
    getSafePermissionLevels({
      allow_controlled_writes: false,
      allowed_permission_levels: ["read_only", "external_approval", "full_access"],
    }),
    ["read_only"],
  );
  assert.deepEqual(
    getSafePermissionLevels({
      allow_controlled_writes: true,
      allowed_permission_levels: ["read_only", "external_approval", "full_access"],
    }),
    ["read_only", "external_approval"],
  );

  // Strong Unknown write gate: read_only unknown does NOT block, write_background unknown MUST block
  const detailWithUnknownWrite = {
    ticket: {
      ticket_id: "tkt-unk",
      status: { state: "waiting", detail: "need_info" },
      remote_session: { status: "active", session_id: "s1", generation: 3 },
    },
    actions: [
      {
        action_id: "act-ro-ok",
        kind: "read_only",
        status: "succeeded",
        tool_name: "list_services",
        action_fingerprint: "fp-ro",
      },
      {
        action_id: "act-ro-unk",
        kind: "read_only",
        status: "unknown",
        tool_name: "list_processes",
        action_fingerprint: "fp-ro-unk",
      },
      {
        action_id: "act-write-unk",
        kind: "write_background",
        status: "unknown",
        tool_name: "control_service",
        action_fingerprint: "fp-write-unk",
      },
      {
        action_id: "act-pending",
        kind: "write_background",
        status: "pending_approval",
        tool_name: "terminate_process",
        action_fingerprint: "fp-pending",
      },
    ],
    checkpoint: { pending_actions: [] },
  };

  assert.equal(hasUnreconciledUnknownAction(detailWithUnknownWrite), true);
  assert.deepEqual(
    getUnreconciledUnknownActions(detailWithUnknownWrite).map((a) => a.action_id),
    ["act-write-unk"],
  );
  assert.deepEqual(
    getPendingApprovalActions(detailWithUnknownWrite).map((a) => a.action_id),
    ["act-pending"],
  );
  assert.deepEqual(
    getSucceededReadonlyActions(detailWithUnknownWrite).map((a) => a.action_id),
    ["act-ro-ok"],
  );

  const panels = resolveInteractivePanels(detailWithUnknownWrite, []);
  assert.equal(panels.blockedByUnknown, true);
  assert.equal(panels.unknownActions.length, 1);
  assert.equal(panels.pendingApprovals.length, 1);

  // HumanTakeover & SessionInvalidated gates
  assert.equal(
    isHumanTakeover({ status: { state: "waiting", detail: "human_takeover" } }),
    true,
  );
  assert.equal(isHumanTakeover(detailWithUnknownWrite), false);
  assert.equal(
    isSessionInvalidated({
      ticket: { status: { state: "running" }, remote_session: { status: "uncertain" } },
    }),
    true,
  );
  assert.equal(describeRemoteSessionStatus("uncertain").tone, "danger");

  // Candidate context extraction clears after confirmation
  const candidateEvents = [
    {
      event_type: "ticket_created",
      payload: {
        candidate_identification_mode: true,
        candidate_context_sources: ["proj-a", "proj-b"],
      },
    },
  ];
  assert.deepEqual(extractCandidateContextSources(candidateEvents), ["proj-a", "proj-b"]);
  assert.deepEqual(
    extractCandidateContextSources([
      ...candidateEvents,
      { event_type: "context_selection_confirmed", payload: { selected_context_sources: ["proj-a"] } },
    ]),
    [],
  );

  // Micro-USD formatting & attachment validation & redaction
  assert.equal(formatMicroUsd(0), "$0.0000");
  assert.equal(formatMicroUsd(5610), "$0.0056");
  assert.equal(formatMicroUsd(1_250_000), "$1.2500");
  assert.equal(validateAttachmentFile({ type: "image/png", size: 1024 }).ok, true);
  assert.equal(validateAttachmentFile({ type: "text/html", size: 100 }).ok, false);
  assert.equal(
    validateAttachmentFile({ type: "image/png", size: 20 * 1024 * 1024 }).ok,
    false,
  );

  const scrubbed = redactSensitiveFields({
    access_code: "123456789",
    relay_approval_id: "00000000-0000-0000-0000-000000000001",
    nested: { api_key: "secret-val", ok: "keep" },
  });
  assert.equal(scrubbed.access_code, "[REDACTED]");
  assert.equal(scrubbed.relay_approval_id, "[REDACTED]");
  assert.equal(scrubbed.nested.api_key, "[REDACTED]");
  assert.equal(scrubbed.nested.ok, "keep");

  assert.ok(
    summarizeEvent({
      event_type: "status_changed",
      payload: { to: { state: "waiting", detail: "need_approval" }, reason: "write_guard" },
    }).includes("等待人工审批"),
  );
});

// ============================================================================
// 5. Static Security Self-Audit on autopilot/web/index.html & assets/*.js
// ============================================================================

test("Static security audit: zero inline script, zero DOM XSS sinks, zero localStorage token, zero query token", () => {
  const indexHtml = fs.readFileSync(path.join(WEB_ROOT, "index.html"), "utf8");

  // Strictly no inline <script> blocks (only <script type="module" src="/assets/app.js"></script>)
  const scriptMatches = [...indexHtml.matchAll(/<script\b([^>]*)>([\s\S]*?)<\/script>/gi)];
  assert.equal(scriptMatches.length, 1, "index.html must contain only the single external module script");
  assert.match(scriptMatches[0][1], /src="\/assets\/app\.js"/i);
  assert.equal(scriptMatches[0][2].trim(), "", "inline script body must be empty");

  // Strictly no inline event handlers (onclick=, onchange=, etc.) or inline style="..."
  assert.doesNotMatch(indexHtml, /\son[a-z]+\s*=/i, "index.html must not contain inline event handlers");
  assert.doesNotMatch(indexHtml, /\sstyle\s*=/i, "index.html must not contain inline style attributes");
  assert.doesNotMatch(indexHtml, /https?:\/\//i, "index.html must not reference external CDN/font URLs");

  const jsFiles = ["api.js", "sse.js", "state.js", "app.js"];
  const forbiddenPatterns = [
    { name: "innerHTML", re: /\binnerHTML\b/ },
    { name: "outerHTML", re: /\bouterHTML\b/ },
    { name: "insertAdjacentHTML", re: /\binsertAdjacentHTML\b/ },
    { name: "document.write", re: /\bdocument\.write\b/ },
    { name: "eval()", re: /\beval\s*\(/ },
    { name: "new Function", re: /\bnew\s+Function\b/ },
    { name: "localStorage", re: /\blocalStorage\b/ },
    { name: "?token= query param", re: /[?&]token=/i },
  ];

  for (const fileName of jsFiles) {
    const content = fs.readFileSync(path.join(WEB_ROOT, "assets", fileName), "utf8");
    for (const check of forbiddenPatterns) {
      assert.doesNotMatch(
        content,
        check.re,
        `${fileName} must not contain forbidden pattern: ${check.name}`,
      );
    }
  }
});

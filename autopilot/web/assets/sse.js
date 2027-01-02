// Streaming SSE client built on fetch() + ReadableStream + TextDecoder({ stream: true }).
// Security guarantees:
// - Authorization: Bearer <token> and Last-Event-ID are ALWAYS sent via HTTP request headers.
// - Token is NEVER placed in URL query strings.
// - Exponential backoff reconnect with full-detail sync hook and AbortController cancellation.

export const DEFAULT_SSE_BACKOFF_MS = Object.freeze([1000, 2000, 4000, 8000, 15000]);

/**
 * Create an incremental SSE parser that safely handles chunk splits, multi-byte UTF-8 boundaries,
 * CRLF/LF/CR line endings, multi-line data fields, comment heartbeats, and Last-Event-ID tracking.
 */
export function createSseParser(onFrame) {
  const decoder = new TextDecoder("utf-8");
  let buffer = "";
  let skipNextLf = false;

  let eventType = "";
  let dataLines = [];
  let pendingId = undefined;
  let lastEventId = null;

  function dispatchIfReady() {
    if (pendingId !== undefined) {
      lastEventId = pendingId;
      pendingId = undefined;
    }
    if (dataLines.length === 0) {
      eventType = "";
      return;
    }
    const frame = {
      id: lastEventId,
      event: eventType || "message",
      data: dataLines.join("\n"),
    };
    eventType = "";
    dataLines = [];
    if (typeof onFrame === "function") {
      onFrame(frame);
    }
  }

  function processLine(line) {
    if (line === "") {
      dispatchIfReady();
      return;
    }
    // Comment heartbeat line (e.g. ": keep-alive")
    if (line.startsWith(":")) {
      return;
    }
    const colonIdx = line.indexOf(":");
    let field;
    let value;
    if (colonIdx === -1) {
      field = line;
      value = "";
    } else {
      field = line.slice(0, colonIdx);
      value = line.slice(colonIdx + 1);
      if (value.startsWith(" ")) {
        value = value.slice(1);
      }
    }

    if (field === "event") {
      eventType = value;
    } else if (field === "data") {
      dataLines.push(value);
    } else if (field === "id") {
      if (!value.includes("\0")) {
        pendingId = value;
      }
    }
  }

  function drainText(text) {
    let input = text;
    if (skipNextLf) {
      skipNextLf = false;
      if (input.startsWith("\n")) {
        input = input.slice(1);
      }
    }
    buffer += input;

    let start = 0;
    for (let i = 0; i < buffer.length; i += 1) {
      const ch = buffer[i];
      if (ch === "\n") {
        processLine(buffer.slice(start, i));
        start = i + 1;
      } else if (ch === "\r") {
        processLine(buffer.slice(start, i));
        if (i + 1 < buffer.length) {
          if (buffer[i + 1] === "\n") {
            i += 1;
          }
          start = i + 1;
        } else {
          skipNextLf = true;
          start = i + 1;
        }
      }
    }
    buffer = buffer.slice(start);
  }

  return {
    feed(chunk) {
      if (chunk === null || chunk === undefined) {
        return;
      }
      if (typeof chunk === "string") {
        drainText(chunk);
        return;
      }
      const decoded = decoder.decode(chunk, { stream: true });
      if (decoded.length > 0) {
        drainText(decoded);
      }
    },

    flush() {
      const tail = decoder.decode();
      if (tail.length > 0) {
        drainText(tail);
      }
      if (buffer.length > 0) {
        processLine(buffer);
        buffer = "";
      }
      dispatchIfReady();
    },

    getLastEventId() {
      return lastEventId;
    },
  };
}

function waitWithSignal(ms, signal) {
  return new Promise((resolve) => {
    if (signal?.aborted) {
      resolve(false);
      return;
    }
    const timer = setTimeout(() => {
      signal?.removeEventListener("abort", onAbort);
      resolve(true);
    }, ms);
    function onAbort() {
      clearTimeout(timer);
      resolve(false);
    }
    signal?.addEventListener("abort", onAbort, { once: true });
  });
}

/**
 * Open a resilient authenticated SSE stream with exponential backoff reconnect.
 * Returns `{ close(), getLastEventId(), done }`.
 */
export function connectTicketEventStream({
  url,
  getToken,
  initialLastEventId = null,
  fetchImpl = globalThis.fetch,
  backoffSchedule = DEFAULT_SSE_BACKOFF_MS,
  shouldReconnect = () => true,
  onEvent,
  onStatusChange,
  onReconnectSync,
  onUnauthorized,
  onError,
  signal: externalSignal,
}) {
  const controller = new AbortController();
  let closed = false;
  let lastEventId =
    initialLastEventId !== null && initialLastEventId !== undefined
      ? String(initialLastEventId)
      : null;

  if (externalSignal) {
    if (externalSignal.aborted) {
      closed = true;
      controller.abort();
    } else {
      externalSignal.addEventListener(
        "abort",
        () => {
          closed = true;
          controller.abort();
        },
        { once: true },
      );
    }
  }

  function setStatus(status) {
    if (typeof onStatusChange === "function") {
      onStatusChange(status);
    }
  }

  const done = (async () => {
    let reconnectAttempt = 0;
    let hasConnectedOnce = false;

    while (!closed && !controller.signal.aborted) {
      const token = typeof getToken === "function" ? String(getToken() || "").trim() : "";
      if (!token) {
        setStatus("disconnected");
        return;
      }

      const headers = new Headers({
        Accept: "text/event-stream",
        "Cache-Control": "no-cache",
        Authorization: `Bearer ${token}`,
      });
      if (lastEventId !== null && lastEventId !== "") {
        headers.set("Last-Event-ID", lastEventId);
      }

      setStatus(hasConnectedOnce ? "reconnecting" : "connecting");

      try {
        const response = await fetchImpl(url, {
          method: "GET",
          headers,
          signal: controller.signal,
        });

        if (response.status === 401) {
          closed = true;
          setStatus("unauthorized");
          if (typeof onUnauthorized === "function") {
            onUnauthorized();
          }
          return;
        }

        if (!response.ok || !response.body) {
          throw new Error(`SSE 连接失败（HTTP ${response.status}）`);
        }

        const isReconnect = hasConnectedOnce;
        hasConnectedOnce = true;
        reconnectAttempt = 0;
        setStatus("connected");

        if (isReconnect && typeof onReconnectSync === "function") {
          try {
            await onReconnectSync();
          } catch (syncErr) {
            if (typeof onError === "function") {
              onError(syncErr);
            }
          }
        }

        const parser = createSseParser((frame) => {
          if (frame.id !== null && frame.id !== undefined && frame.id !== "") {
            lastEventId = String(frame.id);
          }
          if (typeof onEvent === "function") {
            onEvent(frame);
          }
        });

        const reader = response.body.getReader();
        try {
          while (!closed && !controller.signal.aborted) {
            const { value, done: streamDone } = await reader.read();
            if (streamDone) {
              break;
            }
            if (value) {
              parser.feed(value);
            }
          }
          parser.flush();
        } finally {
          try {
            reader.releaseLock();
          } catch {
            // Ignore lock release errors on abort
          }
        }

        if (closed || controller.signal.aborted) {
          break;
        }
        if (typeof shouldReconnect === "function" && !shouldReconnect()) {
          setStatus("closed");
          return;
        }
      } catch (err) {
        if (closed || controller.signal.aborted) {
          break;
        }
        if (typeof onError === "function") {
          onError(err);
        }
      }

      if (closed || controller.signal.aborted) {
        break;
      }
      if (typeof shouldReconnect === "function" && !shouldReconnect()) {
        setStatus("closed");
        return;
      }

      const schedule =
        Array.isArray(backoffSchedule) && backoffSchedule.length > 0
          ? backoffSchedule
          : DEFAULT_SSE_BACKOFF_MS;
      const delayMs = schedule[Math.min(reconnectAttempt, schedule.length - 1)];
      reconnectAttempt += 1;
      setStatus("reconnecting");

      const stillActive = await waitWithSignal(delayMs, controller.signal);
      if (!stillActive) {
        break;
      }
    }

    setStatus("disconnected");
  })();

  return {
    close() {
      closed = true;
      controller.abort();
    },
    getLastEventId() {
      return lastEventId;
    },
    done,
  };
}

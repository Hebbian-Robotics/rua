import {
  context,
  isSpanContextValid,
  SpanKind,
  SpanStatusCode,
  TraceFlags,
  trace,
} from "@opentelemetry/api";
import { TracerProvider } from "@opentelemetry/sdk-trace";

let provider: TracerProvider | undefined;
let outstandingReports = 0;

export function tracingEnabled(enabled = true) {
  const environment = typeof process === "undefined" ? undefined : process.env;
  return (
    enabled &&
    environment?.["OTEL_SDK_DISABLED"]?.toLowerCase() !== "true" &&
    environment?.["OTEL_TRACES_EXPORTER"] !== "none"
  );
}

async function reportTiming(
  send: typeof fetch,
  url: URL,
  authorization: string | null,
  parent: string,
  elapsed: number,
) {
  if (outstandingReports >= 4) return;
  outstandingReports++;
  try {
    const headers = new Headers({
      "content-type": "application/json",
      traceparent: parent,
    });
    if (authorization) headers.set("authorization", authorization);
    const response = await send(url, {
      method: "POST",
      redirect: "error",
      signal: AbortSignal.timeout(2000),
      headers,
      body: JSON.stringify({
        elapsed_ms: Math.min(600000, Math.round(elapsed)),
      }),
    });
    await response.body?.cancel();
  } catch {
    // INVARIANT: Timing reports must never retry or change the operation's result.
  } finally {
    outstandingReports--;
  }
}

export function tracedFetch(
  serverUrl: string,
  send: typeof fetch,
): typeof fetch {
  return async (input, init) => {
    const request = input instanceof Request ? input : undefined;
    const url = new URL(input instanceof Request ? input.url : input);
    if (url.origin !== new URL(serverUrl).origin) return send(input, init);
    const headers = new Headers(init?.headers ?? request?.headers);
    const active = context.active();
    const options = {
      kind: SpanKind.CLIENT,
      attributes: {
        "http.request.method": init?.method ?? request?.method ?? "GET",
      },
    };
    let span = trace
      .getTracer("rua-sdk")
      .startSpan("rua.http.request", options, active);
    // WHY: A sampling decision still produces a valid context. Fall back only for a no-op tracer.
    if (!isSpanContextValid(span.spanContext())) {
      span.end();
      provider ??= new TracerProvider();
      span = provider
        .getTracer("rua-sdk")
        .startSpan("rua.http.request", options, active);
    }
    const { traceId, spanId, traceFlags, traceState } = span.spanContext();
    headers.set(
      "traceparent",
      `00-${traceId}-${spanId}-${traceFlags & TraceFlags.SAMPLED ? "01" : "00"}`,
    );
    if (traceState) headers.set("tracestate", traceState.serialize());
    const started = performance.now();
    try {
      const response = await send(input, { ...init, headers });
      const parent = response.headers.get("x-rua-timing-parent");
      const versionIndex = url.pathname.lastIndexOf("/v1/");
      if (
        parent?.startsWith(`00-${traceId}-`) &&
        versionIndex >= 0 &&
        !response.redirected
      ) {
        const endpoint = new URL(url);
        endpoint.pathname = `${url.pathname.slice(0, versionIndex)}/v1/client-timings`;
        endpoint.search = "";
        endpoint.hash = "";
        void reportTiming(
          send,
          endpoint,
          headers.get("authorization"),
          parent,
          performance.now() - started,
        );
      }
      span.setAttribute("http.response.status_code", response.status);
      if (!response.ok) span.setStatus({ code: SpanStatusCode.ERROR });
      return response;
    } catch (error) {
      span.setStatus({ code: SpanStatusCode.ERROR });
      throw error;
    } finally {
      span.end();
    }
  };
}

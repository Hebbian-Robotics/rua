import {
  context,
  SpanKind,
  SpanStatusCode,
  TraceFlags,
  trace,
} from "@opentelemetry/api";
import { BasicTracerProvider } from "@opentelemetry/sdk-trace-base";

let provider: BasicTracerProvider | undefined;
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
  parent: string,
  elapsed: number,
) {
  if (outstandingReports >= 4) return;
  outstandingReports++;
  try {
    const response = await send(new URL("/v1/client-timings", url), {
      method: "POST",
      redirect: "error",
      signal: AbortSignal.timeout(2000),
      headers: { "content-type": "application/json", traceparent: parent },
      body: JSON.stringify({
        elapsed_ms: Math.min(600000, Math.round(elapsed)),
      }),
    });
    await response.body?.cancel();
  } catch {
    // Timing reports must never retry or change the operation's result.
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
    provider ??= new BasicTracerProvider();
    const span = (
      trace.getSpanContext(active) ? trace.getTracerProvider() : provider
    )
      .getTracer("rua-sdk")
      .startSpan(
        "rua.http.request",
        {
          kind: SpanKind.CLIENT,
          attributes: {
            "http.request.method": init?.method ?? request?.method ?? "GET",
          },
        },
        active,
      );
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
      if (
        parent?.startsWith(`00-${traceId}-`) &&
        url.pathname.startsWith("/v1/") &&
        !response.redirected
      )
        void reportTiming(send, url, parent, performance.now() - started);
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

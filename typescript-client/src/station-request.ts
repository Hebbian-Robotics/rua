import { Effect } from "effect";
import {
  FetchHttpClient,
  HttpClient,
  HttpClientError,
  HttpClientRequest,
  type HttpClientResponse,
  type HttpMethod,
} from "effect/http";
import { z } from "zod";

import { attempt, fromPromise, runSdkEffect } from "./sdk-effect.js";
import { StationHttpError, StationTimeoutError } from "./station-errors.js";

const errorBodySchema = z.object({ detail: z.string() });

/** How long an HTTP request to the station may take. */
const HTTP_TIMEOUT_MILLISECONDS = 30_000;
const MAX_PLAIN_TEXT_ERROR_LENGTH = 500;

/**
 * Provide the fetch-backed HTTP client, resolving `globalThis.fetch` each time the
 * effect runs.
 *
 * WHY: `FetchHttpClient.Fetch` defaults to the `fetch` seen on first use and caches
 * it, so a replaced global `fetch` would otherwise never be used.
 */
export function provideStationHttpClient<Result, Failure, Requirements>(
  effect: Effect.Effect<Result, Failure, Requirements>,
): Effect.Effect<
  Result,
  Failure,
  Exclude<Requirements, HttpClient.HttpClient>
> {
  return Effect.suspend(() =>
    effect.pipe(
      Effect.provide(FetchHttpClient.layer),
      Effect.provideService(FetchHttpClient.Fetch, globalThis.fetch),
    ),
  );
}

function parseJsonOrNull(text: string): unknown {
  try {
    return JSON.parse(text);
  } catch {
    return null;
  }
}

function stationHttpError(
  status: number,
  body: string,
  contentType: string | undefined,
): StationHttpError {
  const detail = errorBodySchema.safeParse(parseJsonOrNull(body));
  const plainText =
    contentType?.split(";")[0] === "text/plain"
      ? body.trim().slice(0, MAX_PLAIN_TEXT_ERROR_LENGTH)
      : "";
  return new StationHttpError(
    status,
    body,
    detail.success ? detail.data.detail : plainText || `HTTP ${status}`,
  );
}

function requireSuccessfulResponse(
  status: number,
  contentType: string | undefined,
  readBody: Effect.Effect<string, unknown>,
) {
  return status >= 200 && status < 300
    ? Effect.void
    : readBody.pipe(
        Effect.orElseSucceed(() => ""),
        Effect.flatMap((body) =>
          Effect.fail(stationHttpError(status, body, contentType)),
        ),
      );
}

type StationUrl = URL | (() => URL);

function stationResponseEffect<Result>(
  url: StationUrl,
  method: HttpMethod.HttpMethod,
  body: unknown,
  consume: (
    response: HttpClientResponse.HttpClientResponse,
  ) => Effect.Effect<Result, unknown>,
): Effect.Effect<Result, unknown, HttpClient.HttpClient> {
  return Effect.gen(function* () {
    const client = HttpClient.withScope(yield* HttpClient.HttpClient);
    const request = yield* attempt(() => {
      const initial = HttpClientRequest.make(method)(
        typeof url === "function" ? url() : url,
      );
      return body === undefined
        ? initial
        : HttpClientRequest.bodyText(
            initial,
            JSON.stringify(body),
            "application/json",
          );
    });
    const response = yield* client.execute(request);
    yield* requireSuccessfulResponse(
      response.status,
      response.headers["content-type"],
      response.text,
    );
    return yield* consume(response);
  }).pipe(
    Effect.scoped,
    withHttpTimeout,
    Effect.provideService(HttpClient.TracerPropagationEnabled, false),
    Effect.mapError((error) =>
      HttpClientError.isHttpClientError(error) &&
      (error.reason._tag === "TransportError" ||
        error.reason._tag === "DecodeError") &&
      error.reason.cause !== undefined
        ? error.reason.cause
        : error,
    ),
  );
}

/**
 * Resolve a route against a station or media base URL, keeping the base path.
 *
 * WHY: `new URL("/cameras", "https://host/prefix")` drops `/prefix`, which breaks
 * stations served behind a reverse proxy path. Trailing slashes on the base are
 * ignored, and the route's dynamic segments must already be percent-encoded.
 */
export function stationRouteUrl(base: string | URL, route: string): URL {
  const baseUrl = new URL(base);
  const prefix = baseUrl.pathname.replace(/\/+$/, "");
  // WHY: assign `pathname` rather than resolving a new URL, because a prefix such as `//rua`
  // would otherwise be read as a network-path reference and replace the host.
  const queryStart = route.indexOf("?");
  const path = queryStart === -1 ? route : route.slice(0, queryStart);
  baseUrl.pathname = `${prefix}${path}`;
  baseUrl.search = queryStart === -1 ? "" : route.slice(queryStart);
  baseUrl.hash = "";
  return baseUrl;
}

/** Decode a JSON route response at the HTTP boundary. */
export function stationParsedJsonEffect<Result>(
  url: StationUrl,
  method: HttpMethod.HttpMethod,
  parse: (payload: unknown) => Result,
  body?: unknown,
): Effect.Effect<Result, unknown, HttpClient.HttpClient> {
  return stationResponseEffect(
    url,
    method,
    body,
    (response) => response.json,
  ).pipe(Effect.flatMap((payload) => attempt(() => parse(payload))));
}

/** Read a binary response before releasing its HTTP scope. */
export function stationBinaryEffect(
  url: StationUrl,
  method: HttpMethod.HttpMethod,
  body?: unknown,
) {
  return stationResponseEffect(url, method, body, (response) =>
    response.arrayBuffer.pipe(
      Effect.map((buffer) => ({
        bytes: new Uint8Array(buffer),
        headers: response.headers,
      })),
    ),
  );
}

/** Send a request whose successful response has no body. */
export function stationVoidEffect(
  url: StationUrl,
  method: HttpMethod.HttpMethod,
  body?: unknown,
) {
  return stationResponseEffect(url, method, body, () => Effect.void);
}

function withHttpTimeout<Value, Failure, Requirements>(
  operation: Effect.Effect<Value, Failure, Requirements>,
) {
  return operation.pipe(
    Effect.timeoutOrElse({
      duration: HTTP_TIMEOUT_MILLISECONDS,
      orElse: () =>
        Effect.fail(new StationTimeoutError("Station request timed out")),
    }),
  );
}

export function runStationEffect<Value>(
  operation: Effect.Effect<Value, unknown, HttpClient.HttpClient>,
  signal?: AbortSignal,
): Promise<Value> {
  return runSdkEffect(operation.pipe(provideStationHttpClient), signal);
}

/** Fetch JSON using browser-relative URLs and standard Fetch options. */
export function stationRequest(
  url: string | URL,
  init?: RequestInit,
): Promise<unknown> {
  const request = Effect.gen(function* () {
    const signal = yield* Effect.abortSignal;
    const response = yield* fromPromise(() => fetch(url, { ...init, signal }));
    yield* requireSuccessfulResponse(
      response.status,
      response.headers.get("content-type") ?? undefined,
      fromPromise(() => response.text()),
    );
    return yield* fromPromise(() => response.json());
  });
  return runSdkEffect(
    withHttpTimeout(Effect.scoped(request)),
    init?.signal ?? undefined,
  );
}

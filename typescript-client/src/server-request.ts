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
import metadata from "../package.json" with { type: "json" };
import { attempt, fromPromise, runSdkEffect } from "./sdk-effect.js";
import { RuaHttpError, RuaTimeoutError } from "./server-errors.js";
import { tracedFetch, tracingEnabled } from "./telemetry.js";

const errorBodySchema = z.object({ detail: z.string() });

/** How long an HTTP request to the server may take. */
const HTTP_TIMEOUT_MILLISECONDS = 30_000;
const MAX_PLAIN_TEXT_ERROR_LENGTH = 500;

export type BearerToken = string | (() => Promise<string>);

function bearerAuthorization(bearerToken: string): string {
  if (
    !/^[A-Za-z0-9._~+/-]+=*$/.test(bearerToken) ||
    bearerToken.trim() !== bearerToken
  ) {
    throw new TypeError("Invalid RUA bearer token");
  }
  return `Bearer ${bearerToken}`;
}

function authenticatedFetch(
  serverUrl: string,
  bearerToken: BearerToken,
  send: typeof fetch,
): typeof fetch {
  const server = new URL(serverUrl);
  // INVARIANT: Credentials travel only over HTTPS, or HTTP to this computer.
  const loopback =
    server.protocol === "http:" &&
    ["127.0.0.1", "[::1]", "localhost"].includes(server.hostname);
  if (server.protocol !== "https:" && !loopback)
    throw new TypeError(
      "RUA sends credentials only to an HTTPS or loopback HTTP API",
    );
  const getAuthorization =
    typeof bearerToken === "function"
      ? async () => bearerAuthorization(await bearerToken())
      : (() => {
          const authorization = bearerAuthorization(bearerToken);
          return () => authorization;
        })();
  return async (input, init) => {
    const url = new URL(input instanceof Request ? input.url : input);
    if (url.origin !== server.origin) return globalThis.fetch(input, init);
    const headers = new Headers(
      init?.headers ?? (input instanceof Request ? input.headers : undefined),
    );
    headers.set("Authorization", await getAuthorization());
    return send(input, { ...init, headers, redirect: "error" });
  };
}

export const clientVersion = metadata.version;

const CONNECTION_HEADER = "X-RUA-Connection";

/** Name the robot connection that a request's commands and jobs belong to. */
function connectedFetch(
  send: typeof fetch,
  connectionId: () => string | undefined,
): typeof fetch {
  return (input, init) => {
    const id = connectionId();
    if (id === undefined) return send(input, init);
    const headers = new Headers(
      init?.headers ?? (input instanceof Request ? input.headers : undefined),
    );
    headers.set(CONNECTION_HEADER, id);
    return send(input, { ...init, headers });
  };
}

/** Provide the same HTTP transport to request effects and long-lived streams. */
export function createServerTransport(
  serverUrl: string,
  bearerToken?: BearerToken,
  telemetry = true,
  connectionId?: () => string | undefined,
) {
  const send: typeof fetch = (input, init) => {
    const headers = new Headers(
      init?.headers ?? (input instanceof Request ? input.headers : undefined),
    );
    headers.set("X-Rua-Client-Version", clientVersion);
    return globalThis.fetch(input, { ...init, headers });
  };
  const traced = tracingEnabled(telemetry)
    ? tracedFetch(serverUrl, send)
    : send;
  const authenticated =
    bearerToken === undefined
      ? traced
      : authenticatedFetch(serverUrl, bearerToken, traced);
  const transport =
    connectionId === undefined
      ? authenticated
      : connectedFetch(authenticated, connectionId);

  function provide<Result, Failure, Requirements>(
    effect: Effect.Effect<Result, Failure, Requirements>,
  ): Effect.Effect<
    Result,
    Failure,
    Exclude<Requirements, HttpClient.HttpClient>
  > {
    // WHY: Resolve global fetch at runtime so callers and tests can replace it.
    return Effect.suspend(() =>
      effect.pipe(
        Effect.provide(FetchHttpClient.layer),
        Effect.provideService(FetchHttpClient.Fetch, transport),
      ),
    );
  }

  function run<Value>(
    operation: Effect.Effect<Value, unknown, HttpClient.HttpClient>,
    signal?: AbortSignal,
  ): Promise<Value> {
    return runSdkEffect(operation.pipe(provide), signal);
  }

  return { provide, run };
}

function parseJsonOrNull(text: string): unknown {
  try {
    return JSON.parse(text);
  } catch {
    return null;
  }
}

function serverHttpError(
  status: number,
  body: string,
  contentType: string | undefined,
): RuaHttpError {
  const detail = errorBodySchema.safeParse(parseJsonOrNull(body));
  const plainText =
    contentType?.split(";")[0] === "text/plain"
      ? body.trim().slice(0, MAX_PLAIN_TEXT_ERROR_LENGTH)
      : "";
  return new RuaHttpError(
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
          Effect.fail(serverHttpError(status, body, contentType)),
        ),
      );
}

type ServerUrl = URL | (() => URL);

function serverResponseEffect<Result>(
  url: ServerUrl,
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
 * Resolve a route against a server or media base URL, keeping the base path.
 *
 * WHY: `new URL("/cameras", "https://host/prefix")` drops `/prefix`, which breaks
 * servers served behind a reverse proxy path. Trailing slashes on the base are
 * ignored, and the route's dynamic segments must already be percent-encoded.
 */
export function serverRouteUrl(
  base: string | URL,
  route: string,
  query: Record<string, string | undefined> = {},
): URL {
  const baseUrl = new URL(base);
  const prefix = baseUrl.pathname.replace(/\/+$/, "");
  // WHY: assign `pathname` rather than resolving a new URL, because a prefix such as `//rua`
  // would otherwise be read as a network-path reference and replace the host.
  const queryStart = route.indexOf("?");
  const path = queryStart === -1 ? route : route.slice(0, queryStart);
  baseUrl.pathname = `${prefix}${path}`;
  baseUrl.search = queryStart === -1 ? "" : route.slice(queryStart);
  for (const [key, value] of Object.entries(query)) {
    if (value !== undefined) baseUrl.searchParams.set(key, value);
  }
  baseUrl.hash = "";
  return baseUrl;
}

/** Decode a JSON route response at the HTTP boundary. */
export function serverParsedJsonEffect<Result>(
  url: ServerUrl,
  method: HttpMethod.HttpMethod,
  parse: (payload: unknown) => Result,
  body?: unknown,
): Effect.Effect<Result, unknown, HttpClient.HttpClient> {
  return serverResponseEffect(
    url,
    method,
    body,
    (response) => response.json,
  ).pipe(Effect.flatMap((payload) => attempt(() => parse(payload))));
}

/** Read a binary response before releasing its HTTP scope. */
export function serverBinaryEffect(
  url: ServerUrl,
  method: HttpMethod.HttpMethod,
  body?: unknown,
) {
  return serverResponseEffect(url, method, body, (response) =>
    response.arrayBuffer.pipe(
      Effect.map((buffer) => ({
        bytes: new Uint8Array(buffer),
        headers: response.headers,
      })),
    ),
  );
}

/** Send a request whose successful response has no body. */
export function serverVoidEffect(
  url: ServerUrl,
  method: HttpMethod.HttpMethod,
  body?: unknown,
) {
  return serverResponseEffect(url, method, body, () => Effect.void);
}

function withHttpTimeout<Value, Failure, Requirements>(
  operation: Effect.Effect<Value, Failure, Requirements>,
) {
  return operation.pipe(
    Effect.timeoutOrElse({
      duration: HTTP_TIMEOUT_MILLISECONDS,
      orElse: () =>
        Effect.fail(new RuaTimeoutError("Server request timed out")),
    }),
  );
}

/** Fetch JSON using browser-relative URLs and standard Fetch options. */
export function ruaRequest(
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

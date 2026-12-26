import { createServer } from "node:http";
import type { AddressInfo } from "node:net";
import { trace } from "@opentelemetry/api";
import {
  InMemorySpanExporter,
  SimpleSpanProcessor,
  TracerProvider,
} from "@opentelemetry/sdk-trace";
import { afterEach, expect, test, vi } from "vitest";

import {
  connectRobot,
  createRuaApi,
  createRuaHttpClient,
  RobotSelectionError,
  ruaRequest,
} from "../src/index.js";

afterEach(() => vi.unstubAllGlobals());

function stubFetch(answer: (url: URL) => Response) {
  const requested: Array<{ url: string; method: string; body: unknown }> = [];
  vi.stubGlobal(
    "fetch",
    vi.fn(async (url: URL, init?: RequestInit) => {
      requested.push({
        url: String(url),
        method: init?.method ?? "GET",
        body:
          init?.body === undefined
            ? undefined
            : await new Request(url, init).text(),
      });
      return answer(url);
    }),
  );
  return requested;
}

test("robot clients use the robot URL and the API reads the version at its root", async () => {
  const capabilities = {
    remote_cameras: false,
    recording: true,
  };
  const version = { version: "1.2.3", commit: null, binary_commit: null };
  const apiUrl = "http://server:8792";
  const robotId = "00000000-0000-4000-8000-0000000000aa";
  const robotUrl = `${apiUrl}/v1/robots/${robotId}`;
  const robot = {
    id: robotId,
    workspace_id: "lab",
    alias: "bench",
    location_name: null,
    control_groups: [],
    cameras: null,
    readiness: "ready",
    reservation: "available",
    can_control: true,
  };
  const requested = stubFetch((url) => {
    if (url.href === `${apiUrl}/v1/robots`) return Response.json([robot]);
    if (url.href === `${robotUrl}/capabilities`)
      return Response.json(capabilities);
    if (url.href === `${apiUrl}/version`) return Response.json(version);
    return new Response(null, { status: 404 });
  });
  const live = await connectRobot(apiUrl, { robot: "bench" });
  try {
    for (const client of [createRuaHttpClient({ serverUrl: robotUrl }), live])
      await expect(client.getServerCapabilities()).resolves.toEqual({
        ...capabilities,
        recording_required: false,
      });
    await expect(createRuaApi(apiUrl).getServerVersion()).resolves.toEqual(
      version,
    );
    await expect(
      connectRobot(apiUrl, { robot: "missing" }),
    ).rejects.toBeInstanceOf(RobotSelectionError);
    expect(requested.map(({ url }) => new URL(url).pathname)).toEqual([
      "/v1/robots",
      `/v1/robots/${robotId}/capabilities`,
      `/v1/robots/${robotId}/capabilities`,
      "/version",
      "/v1/robots",
    ]);
  } finally {
    live.close();
  }
});

test("cameras list only the available ones and snapshots carry the capture time", async () => {
  const requested = stubFetch((url) =>
    url.pathname === "/cameras"
      ? Response.json([
          { name: "wrist", available: true },
          { name: "gone", available: false },
        ])
      : new Response(new Uint8Array([1, 2, 3]), {
          headers: { "X-Captured-At-Unix-Ns": "1700000000000000001" },
        }),
  );
  const client = createRuaHttpClient({ serverUrl: "http://server:8792" });
  expect(await client.cameraNames()).toEqual(["wrist"]);
  const frame = await client.cameraJpeg("wrist");
  expect([...frame.jpeg]).toEqual([1, 2, 3]);
  expect(frame.capturedAtUnixNanoseconds).toBe(1700000000000000001n);
  expect(requested.map(({ url }) => url)).toEqual([
    "http://server:8792/cameras",
    "http://server:8792/cameras/wrist",
  ]);
});

test("camera bytes remain readable until a streamed response finishes", async () => {
  let finishResponse: () => void = () => {};
  let notifyFirstChunk: () => void = () => {};
  const firstChunk = new Promise<void>((resolve) => {
    notifyFirstChunk = resolve;
  });
  const server = createServer((_request, response) => {
    response.writeHead(200, { "Content-Type": "image/jpeg" });
    response.write(new Uint8Array([1, 2]));
    finishResponse = () => response.end(new Uint8Array([3, 4]));
    notifyFirstChunk();
  });
  await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", resolve));
  const address = server.address() as AddressInfo;
  try {
    const frame = createRuaHttpClient({
      serverUrl: `http://127.0.0.1:${address.port}`,
    }).cameraJpeg("wrist");
    await firstChunk;
    finishResponse();
    expect([...(await frame).jpeg]).toEqual([1, 2, 3, 4]);
  } finally {
    server.closeAllConnections();
    await new Promise<void>((resolve, reject) =>
      server.close((error) => (error ? reject(error) : resolve())),
    );
  }
});

test("camera requests send the bearer token only to the configured server origin", async () => {
  const receivedAuthorization: (string | undefined)[] = [];
  const server = createServer((request, response) => {
    receivedAuthorization.push(request.headers.authorization);
    if (request.url === "/cameras/redirect")
      response.writeHead(302, { Location: "/cameras/wrist" }).end();
    else response.end(new Uint8Array([1, 2, 3]));
  });
  await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", resolve));
  const address = server.address() as AddressInfo;
  const serverUrl = `http://127.0.0.1:${address.port}`;
  const bearerToken = "test-team-token";
  try {
    const gateway = createRuaHttpClient({ serverUrl, bearerToken });
    expect([...(await gateway.cameraJpeg("wrist")).jpeg]).toEqual([1, 2, 3]);
    await expect(gateway.cameraJpeg("redirect")).rejects.toThrow();

    expect(receivedAuthorization).toEqual([
      `Bearer ${bearerToken}`,
      `Bearer ${bearerToken}`,
    ]);
  } finally {
    server.closeAllConnections();
    await new Promise<void>((resolve, reject) =>
      server.close((error) => (error ? reject(error) : resolve())),
    );
  }
});

test("a camera without a frame uses the server for diagnostics", async () => {
  const requested = stubFetch((url) => {
    if (url.pathname === "/cameras")
      return Response.json([{ name: "wrist", available: false }]);
    if (url.pathname === "/media/status")
      return Response.json({
        service: { state: "running" },
        cameras: {
          wrist: { state: "ambiguous" },
          front: { state: "capturing", publication: { state: "publishing" } },
        },
      });
    return new Response("", { status: 404 });
  });
  const failure = await createRuaHttpClient({
    serverUrl: "http://server:8792",
  })
    .cameraJpeg("wrist")
    .catch((error: unknown) => error);
  expect(failure).toMatchObject({
    name: "CameraUnavailableError",
    camera: "wrist",
    listed: [{ name: "wrist", available: false }],
    lastError: expect.stringContaining("multiple matching devices"),
  });
  expect(String(failure)).toContain("wrist (unavailable)");
  expect(String(failure)).toContain(
    "last error: USB camera is ambiguous (multiple matching devices)",
  );
  expect(requested.map(({ url }) => url)).toEqual([
    "http://server:8792/cameras/wrist",
    "http://server:8792/cameras",
    "http://server:8792/media/status",
  ]);
});

test("camera invites post to the server and traces are listed and downloaded from it", async () => {
  const requested = stubFetch((url) => {
    if (url.pathname === "/media/camera-invites")
      return Response.json({
        camera_name: "table",
        url: "https://x",
        qr_code_image: "data:",
        server_url: "wss://camera.example",
        token: "publishing-token",
      });
    if (url.pathname === "/traces")
      return Response.json([
        { id: "trace-a", name: "a.gz", sizeBytes: 5, modifiedUnixSeconds: 1.5 },
      ]);
    return new Response(new Uint8Array([31, 139]));
  });
  const client = createRuaHttpClient({ serverUrl: "http://server:1" });
  expect(await client.cameraInvite("table")).toMatchObject({
    camera_name: "table",
    server_url: "wss://camera.example",
    token: "publishing-token",
  });
  expect(requested[0]).toMatchObject({
    method: "POST",
    body: JSON.stringify({ label: "table" }),
  });
  expect(await client.listTraces()).toEqual([
    { id: "trace-a", name: "a.gz", sizeBytes: 5, modifiedUnixSeconds: 1.5 },
  ]);
  expect([...(await client.downloadTrace("trace-a"))]).toEqual([31, 139]);
});

test("an error status is a RuaHttpError carrying the server's detail", async () => {
  stubFetch(() => Response.json({ detail: "no such trace" }, { status: 404 }));
  const failure = await createRuaHttpClient()
    .downloadTrace("x")
    .catch((error: unknown) => error);
  expect(failure).toMatchObject({
    name: "RuaHttpError",
    status: 404,
    message: "no such trace",
  });
});

test("a plain-text HTTP rejection keeps the server's explanation", async () => {
  stubFetch(
    () =>
      new Response("Failed to parse the request: unknown command", {
        status: 422,
      }),
  );
  await expect(
    createRuaHttpClient().cameraInvite("table"),
  ).rejects.toMatchObject({
    name: "RuaHttpError",
    status: 422,
    message: "Failed to parse the request: unknown command",
  });
});

test("aborting a JSON request releases an unfinished response body", async () => {
  let headersReceived: () => void = () => {};
  let responseClosed: () => void = () => {};
  const received = new Promise<void>((resolve) => {
    headersReceived = resolve;
  });
  const closed = new Promise<void>((resolve) => {
    responseClosed = resolve;
  });
  const server = createServer((_request, response) => {
    response.on("close", responseClosed);
    response.writeHead(200, { "Content-Type": "application/json" });
    response.write('{"partial":');
  });
  await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", resolve));
  const address = server.address() as AddressInfo;
  const originalFetch = globalThis.fetch;
  vi.stubGlobal("fetch", async (...args: Parameters<typeof fetch>) => {
    const response = await originalFetch(...args);
    headersReceived();
    return response;
  });
  const controller = new AbortController();
  try {
    const request = ruaRequest(`http://127.0.0.1:${address.port}/state`, {
      signal: controller.signal,
    });
    const reason = new Error("Stop waiting for the response");
    const rejection = expect(request).rejects.toBe(reason);
    await received;
    controller.abort(reason);
    await rejection;
    await closed;
  } finally {
    server.closeAllConnections();
    await new Promise<void>((resolve, reject) =>
      server.close((error) => (error ? reject(error) : resolve())),
    );
  }
});

test.each([
  ["https://server.example/rua", "https://server.example/rua"],
  ["https://server.example/rua/", "https://server.example/rua"],
  ["https://server.example/", "https://server.example"],
  ["https://server.example", "https://server.example"],
])(
  "server URL %s keeps its path prefix for routes and encodes segments",
  async (serverUrl, expectedBase) => {
    const requested = stubFetch(() => Response.json([]));
    const client = createRuaHttpClient({ serverUrl });
    await client.cameraNames();
    await client.downloadTrace("a b/c.gz").catch(() => undefined);
    expect(requested.map(({ url }) => url)).toEqual([
      `${expectedBase}/cameras`,
      `${expectedBase}/traces/a%20b%2Fc.gz`,
    ]);
  },
);

test.each([
  ["https://server.example//rua/", "https://server.example//rua"],
  [
    "https://server.example//media.example",
    "https://server.example//media.example",
  ],
])(
  "server URL %s with a leading double slash keeps its host",
  async (serverUrl, expectedBase) => {
    const requested = stubFetch(() => Response.json([]));
    await createRuaHttpClient({ serverUrl }).cameraNames();
    expect(requested.map(({ url }) => url)).toEqual([
      `${expectedBase}/cameras`,
    ]);
    expect(new URL(requested[0]?.url ?? "").host).toBe("server.example");
  },
);

test("camera diagnostics preserve the server prefix", async () => {
  const requested = stubFetch((url) =>
    url.pathname === "/rua-server/media/status"
      ? Response.json({
          service: { state: "running" },
          cameras: { wrist: { state: "ambiguous" } },
        })
      : url.pathname === "/rua-server/cameras"
        ? Response.json([{ name: "wrist", available: false }])
        : new Response("", { status: 404 }),
  );
  const failure = await createRuaHttpClient({
    serverUrl: "https://server.example/rua-server/",
  })
    .cameraJpeg("wrist")
    .catch((error: unknown) => error);
  expect(failure).toMatchObject({
    name: "CameraUnavailableError",
    lastError: expect.stringContaining("multiple matching devices"),
  });
  expect(requested.map(({ url }) => url)).toEqual([
    "https://server.example/rua-server/cameras/wrist",
    "https://server.example/rua-server/cameras",
    "https://server.example/rua-server/media/status",
  ]);
});

test("workspace timing follows the server span and respects the client opt-out", async () => {
  const requests: Array<{
    path: string | undefined;
    parent: string | undefined;
    body: string;
  }> = [];
  const server = createServer(async (request, response) => {
    let body = "";
    for await (const chunk of request) body += chunk;
    const parent = request.headers["traceparent"];
    if (Array.isArray(parent)) throw new Error("duplicate parent");
    requests.push({ path: request.url, parent, body });
    if (request.url === "/lab/v1/client-timings") {
      expect(request.headers.authorization).toBe("Bearer test-token");
      response.writeHead(204).end();
      return;
    }
    if (parent)
      response.setHeader(
        "x-rua-timing-parent",
        `00-${parent.split("-")[1]}-1234567890abcdef-01`,
      );
    response
      .setHeader("content-type", "application/json")
      .end('{"workspaces":[]}');
  });
  await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", resolve));
  try {
    const url = `http://127.0.0.1:${(server.address() as AddressInfo).port}/lab`;
    const bearerToken = vi.fn(async () => "test-token");
    await createRuaApi(url, { bearerToken }).listWorkspaces();
    await vi.waitFor(() => expect(requests).toHaveLength(2));
    expect(bearerToken).toHaveBeenCalledTimes(1);
    expect(requests[0]?.parent).toMatch(/^00-[a-f0-9]{32}-[a-f0-9]{16}-01$/);
    expect(requests[1]?.path).toBe("/lab/v1/client-timings");
    expect(requests[1]?.parent).toBe(
      `00-${requests[0]?.parent?.split("-")[1]}-1234567890abcdef-01`,
    );
    expect(JSON.parse(requests[1]?.body ?? "")).toEqual({
      elapsed_ms: expect.any(Number),
    });
    await createRuaApi(url, { telemetry: false }).listWorkspaces();
    expect(requests[2]?.parent).toBeUndefined();
  } finally {
    server.close();
    server.closeAllConnections();
  }
});

test("the application exporter receives SDK requests outside an active span", async () => {
  const exporter = new InMemorySpanExporter();
  const provider = new TracerProvider({
    spanProcessors: [new SimpleSpanProcessor({ exporter })],
  });
  trace.setGlobalTracerProvider(provider);
  try {
    stubFetch(() => Response.json({ workspaces: [] }));
    await createRuaApi("https://server.example").listWorkspaces();
    await provider.forceFlush();
    expect(exporter.getFinishedSpans().map((span) => span.name)).toContain(
      "rua.http.request",
    );
  } finally {
    trace.disable();
    await provider.shutdown();
  }
});

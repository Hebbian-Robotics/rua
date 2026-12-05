import { createServer } from "node:http";
import type { AddressInfo } from "node:net";
import { afterEach, expect, test, vi } from "vitest";

import { createRuaHttpClient, ruaRequest } from "../src/index.js";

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

    const directMedia = createRuaHttpClient({
      serverUrl: "https://gateway.example",
      mediaUrl: serverUrl,
      bearerToken,
    });
    expect([...(await directMedia.cameraJpeg("wrist")).jpeg]).toEqual([
      1, 2, 3,
    ]);
    expect(receivedAuthorization).toEqual([
      `Bearer ${bearerToken}`,
      `Bearer ${bearerToken}`,
      undefined,
    ]);
  } finally {
    server.closeAllConnections();
    await new Promise<void>((resolve, reject) =>
      server.close((error) => (error ? reject(error) : resolve())),
    );
  }
});

test("a camera without a frame checks the configured direct media service", async () => {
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
    mediaUrl: "http://server:8781",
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
    "http://server:8781/cameras/wrist",
    "http://server:8781/cameras",
    "http://server:8792/media/status",
  ]);
});

test("phone invites post to the server and traces are listed and downloaded from it", async () => {
  const requested = stubFetch((url) => {
    if (url.pathname === "/media/phone-invites")
      return Response.json({
        camera_name: "phone_table",
        url: "https://x",
        qr_code_image: "data:",
      });
    if (url.pathname === "/traces")
      return Response.json([
        { id: "trace-a", name: "a.gz", sizeBytes: 5, modifiedUnixSeconds: 1.5 },
      ]);
    return new Response(new Uint8Array([31, 139]));
  });
  const client = createRuaHttpClient({ serverUrl: "http://server:1" });
  expect((await client.phoneInvite("table")).camera_name).toBe("phone_table");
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
    createRuaHttpClient().phoneInvite("table"),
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

test("server and media prefixes are kept independently, including for camera diagnostics", async () => {
  const requested = stubFetch((url) =>
    url.pathname === "/rua-server/media/status"
      ? Response.json({
          service: { state: "running" },
          cameras: { wrist: { state: "ambiguous" } },
        })
      : url.pathname === "/rua-media/cameras"
        ? Response.json([{ name: "wrist", available: false }])
        : new Response("", { status: 404 }),
  );
  const failure = await createRuaHttpClient({
    serverUrl: "https://server.example/rua-server/",
    mediaUrl: "https://media.example/rua-media",
  })
    .cameraJpeg("wrist")
    .catch((error: unknown) => error);
  expect(failure).toMatchObject({
    name: "CameraUnavailableError",
    lastError: expect.stringContaining("multiple matching devices"),
  });
  expect(requested.map(({ url }) => url)).toEqual([
    "https://media.example/rua-media/cameras/wrist",
    "https://media.example/rua-media/cameras",
    "https://server.example/rua-server/media/status",
  ]);
});

test("a media URL with a prefix and a server URL without one stay separate", async () => {
  const requested = stubFetch(() => Response.json([]));
  await createRuaHttpClient({
    serverUrl: "http://server:8792",
    mediaUrl: "https://media.example/rua-media",
  }).cameraNames();
  expect(requested.map(({ url }) => url)).toEqual([
    "https://media.example/rua-media/cameras",
  ]);
});

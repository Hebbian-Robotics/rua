import { spawn } from "node:child_process";
import { once } from "node:events";
import { createServer } from "node:http";
import { createInterface } from "node:readline";
import { fileURLToPath } from "node:url";
import { expect, test } from "vitest";

const checkout = fileURLToPath(new URL("../../../../../", import.meta.url));

test("viewer forwards its routes to the selected robot", async () => {
  const robotId = "00000000-0000-4000-8000-0000000000aa";
  const upstream = createServer((request, response) =>
    response.end(
      request.url === "/v1/robots"
        ? JSON.stringify([
            {
              id: robotId,
              workspace_id: "lab",
              control_groups: [],
              cameras: null,
              readiness: "ready",
              reservation: "available",
              can_control: true,
            },
          ])
        : request.url,
    ),
  );
  upstream.listen(0, "127.0.0.1");
  await once(upstream, "listening");
  try {
    const address = upstream.address();
    if (!address || typeof address === "string")
      throw new Error("Expected a TCP address for the upstream");
    const origin = `http://127.0.0.1:${address.port}`;
    const viewer = spawn(
      process.execPath,
      [
        "--conditions=development",
        "--import",
        "tsx",
        "examples/typescript/viewer/server/src/main.ts",
      ],
      {
        cwd: checkout,
        env: {
          ...process.env,
          AGENT_HOST: "127.0.0.1",
          AGENT_PORT: "0",
          RUA_API_URL: origin,
          RUA_ROBOT: "",
        },
        stdio: ["ignore", "pipe", "inherit"],
      },
    );
    const closed = once(viewer, "close");
    const startupTimeout = setTimeout(() => viewer.kill(), 10_000);
    try {
      const lines = createInterface({ input: viewer.stdout });
      let viewerUrl: string | undefined;
      for await (const line of lines) {
        viewerUrl = /^Viewer on (http:\/\/127\.0\.0\.1:\d+),/.exec(line)?.[1];
        if (viewerUrl) break;
      }
      if (!viewerUrl)
        throw new Error("The viewer did not announce its address");
      clearTimeout(startupTimeout);

      const requests = [
        "/api/controller?detail=1",
        "/api/cameras/wrist%20camera",
        "/model/arm/robot.urdf",
      ];
      const paths = await Promise.all(
        requests.map(async (path) => {
          const response = await fetch(`${viewerUrl}${path}`, {
            signal: AbortSignal.timeout(5_000),
          });
          return response.text();
        }),
      );
      expect(paths).toEqual([
        `/v1/robots/${robotId}/controller?detail=1`,
        `/v1/robots/${robotId}/cameras/wrist%20camera`,
        `/v1/robots/${robotId}/model/arm/robot.urdf`,
      ]);
    } finally {
      clearTimeout(startupTimeout);
      viewer.kill();
      await closed;
    }
  } finally {
    upstream.closeAllConnections();
    await new Promise<void>((resolve) => upstream.close(() => resolve()));
  }
}, 20_000);

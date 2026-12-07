import { spawn } from "node:child_process";
import { once } from "node:events";
import { createServer } from "node:http";
import { createInterface } from "node:readline";
import { fileURLToPath } from "node:url";
import { expect, test } from "vitest";

const checkout = fileURLToPath(new URL("../../../../../", import.meta.url));

test("viewer forwards routes under their configured upstream prefixes", async () => {
  const upstream = createServer((request, response) =>
    response.end(request.url),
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
          HEBBIAN_RUA_SERVER_URL: `${origin}/gateway/rua///`,
          HEBBIAN_MEDIA_SERVER: `${origin}/gateway/media/`,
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
        "/api/controllers?detail=1",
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
        "/gateway/rua/controllers?detail=1",
        "/gateway/media/cameras/wrist%20camera",
        "/gateway/rua/model/arm/robot.urdf",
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

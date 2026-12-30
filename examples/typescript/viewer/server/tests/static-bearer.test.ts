import { spawn } from "node:child_process";
import { once } from "node:events";
import { mkdtemp, rm, writeFile } from "node:fs/promises";
import { createServer } from "node:http";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { createInterface } from "node:readline";
import { fileURLToPath } from "node:url";
import { expect, test } from "vitest";
import { defaultApiUrlForToken } from "../src/cloud-connection.js";

const jwt = `header.${Buffer.from(
  JSON.stringify({ iss: "https://api.hebbianrobotics.com" }),
).toString("base64url")}.signature`;

const formerCloudIssuerJwt = `header.${Buffer.from(
  JSON.stringify({ iss: "https://mybtjxwounfbatvdperz.supabase.co/auth/v1" }),
).toString("base64url")}.signature`;

test("only a RUA Cloud account token selects Hebbian RUA Cloud implicitly", () => {
  expect(defaultApiUrlForToken(`rua_cloud_account_${"a".repeat(64)}`)).toBe(
    "https://api.hebbianrobotics.com",
  );
  for (const token of [
    `rua_account_${"a".repeat(64)}`,
    "opaque-token",
    formerCloudIssuerJwt,
    jwt,
  ]) {
    expect(() => defaultApiUrlForToken(token)).toThrow(
      "Set --api-url or RUA_API_URL",
    );
  }
});

test("the viewer sends a JWT to the configured API without calling the RUA CLI", async () => {
  const token = formerCloudIssuerJwt;
  const requests: {
    path: string | undefined;
    authorization: string | undefined;
  }[] = [];
  const upstream = createServer((request, response) => {
    requests.push({
      path: request.url,
      authorization: request.headers.authorization,
    });
    const result =
      request.url === "/v1/robots"
        ? [
            {
              id: "robot",
              workspace_id: "a",
              control_groups: [
                {
                  id: "hardware-id",
                  name: "Left arm",
                  role: "left",
                  feedback_fresh: false,
                },
              ],
              cameras: null,
              readiness: "offline",
              reservation: "unknown",
              can_control: true,
            },
          ]
        : { phase: "online" };
    response.setHeader("Content-Type", "application/json");
    response.end(JSON.stringify(result));
  });
  upstream.listen(0, "127.0.0.1");
  await once(upstream, "listening");
  const address = upstream.address();
  if (!address || typeof address === "string") {
    upstream.close();
    throw new Error("Test upstream did not publish a TCP address.");
  }
  const directory = await mkdtemp(join(tmpdir(), "rua-viewer-bearer-"));
  const entry = fileURLToPath(new URL("../src/main.ts", import.meta.url));
  const tsx = fileURLToPath(import.meta.resolve("tsx"));
  await writeFile(
    join(directory, ".env"),
    `RUA_API_URL=http://127.0.0.1:${address.port}\nRUA_API_TOKEN=${token}\n`,
  );
  const environment: NodeJS.ProcessEnv = {
    ...process.env,
    AGENT_HOST: "127.0.0.1",
    AGENT_PORT: "0",
    RUA_EXECUTABLE: join(directory, "missing-rua"),
  };
  delete environment["RUA_API_TOKEN"];
  delete environment["HEBBIAN_RUA_BEARER_COMMAND"];
  delete environment["RUA_API_URL"];
  delete environment["RUA_ROBOT"];
  const child = spawn(
    process.execPath,
    ["--conditions=development", "--import", tsx, entry],
    {
      cwd: directory,
      env: environment,
      stdio: ["ignore", "pipe", "pipe"],
      timeout: 8000,
    },
  );
  const closed = once(child, "close");
  let startupError = "";
  child.stderr.setEncoding("utf8").on("data", (data: string) => {
    startupError += data;
  });
  try {
    let viewerOrigin: string | undefined;
    for await (const line of createInterface({ input: child.stdout })) {
      const match = /^Viewer on (http:\/\/127\.0\.0\.1:\d+),/.exec(line);
      if (match) {
        viewerOrigin = match[1];
        break;
      }
    }
    if (!viewerOrigin)
      throw new Error(`The viewer did not start: ${startupError}`);
    const response = await fetch(`${viewerOrigin}/api/controller`, {
      signal: AbortSignal.timeout(2000),
    });
    expect(response.status).toBe(200);
    expect(await response.json()).toEqual({ phase: "online" });
    expect(requests).toEqual([
      { path: "/v1/robots", authorization: `Bearer ${token}` },
      {
        path: "/v1/robots/robot/controller",
        authorization: `Bearer ${token}`,
      },
    ]);
  } finally {
    child.kill();
    await closed;
    upstream.close();
    await rm(directory, { recursive: true, force: true });
  }
}, 10000);

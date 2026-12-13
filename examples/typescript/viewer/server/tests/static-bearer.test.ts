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

test("only a production account issuer selects Rua Cloud implicitly", () => {
  const tokenWithIssuer = (iss: string) =>
    `header.${Buffer.from(JSON.stringify({ iss })).toString("base64url")}.signature`;
  expect(
    defaultApiUrlForToken(
      tokenWithIssuer("https://mybtjxwounfbatvdperz.supabase.co/auth/v1"),
    ),
  ).toBe("https://api.hebbianrobotics.com");
  expect(defaultApiUrlForToken(`rua_cloud_account_${"a".repeat(64)}`)).toBe(
    "https://api.hebbianrobotics.com",
  );
  for (const token of [
    `rua_account_${"a".repeat(64)}`,
    "opaque-token",
    tokenWithIssuer("https://self-hosted.example"),
  ]) {
    expect(() => defaultApiUrlForToken(token)).toThrow(
      "Set --api-url or RUA_API_URL",
    );
  }
});

test("the viewer uses a token from .env without calling the Rua CLI", async () => {
  const token = "test-viewer-token";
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
      request.url === "/v1/workspaces"
        ? {
            workspaces: [
              { workspace: { id: "a", name: "Lab" }, role: "member" },
            ],
          }
        : request.url === "/v1/workspaces/a/robots"
          ? [
              {
                id: "robot",
                workspace_id: "a",
                controller_id: "lab",
                shared_runtime: false,
                arms: [
                  {
                    id: "hardware-id",
                    name: "Arm",
                    role: "left",
                    feedback_fresh: false,
                  },
                ],
                readiness: "offline",
                reservation: "unknown",
                can_control: true,
              },
            ]
          : [];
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
  delete environment["HEBBIAN_RUA_SERVER_URL"];
  delete environment["RUA_API_URL"];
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
    const response = await fetch(`${viewerOrigin}/api/controllers`, {
      signal: AbortSignal.timeout(2000),
    });
    expect(response.status).toBe(200);
    expect(await response.json()).toEqual([]);
    expect(
      requests
        .slice(0, 2)
        .map(({ path }) => path)
        .sort(),
    ).toEqual(["/v1/workspaces", "/v1/workspaces/a/robots"]);
    expect(
      requests.every(
        ({ authorization }) => authorization === `Bearer ${token}`,
      ),
    ).toBe(true);
    expect(requests.slice(2)).toEqual([
      {
        path: "/v1/controllers/lab/controllers",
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

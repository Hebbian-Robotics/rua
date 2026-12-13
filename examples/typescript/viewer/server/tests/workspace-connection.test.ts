import { once } from "node:events";
import { createServer } from "node:http";
import { afterAll, beforeAll, describe, expect, test } from "vitest";
import { workspaceViewerConnection } from "../src/workspace-connection.js";

const arm = (id: string, role: string) => ({
  id,
  name: id,
  role,
  feedback_fresh: false,
});
const solo = {
  id: "first",
  alias: "picker",
  location_name: "rack-a",
  workspace_id: "a",
  controller_id: "solo",
  shared_runtime: false,
  arms: [arm("one", "left")],
  readiness: "offline",
  reservation: "unknown",
  can_control: true,
};
const pair = {
  ...solo,
  id: "second",
  location_name: "rack-b",
  workspace_id: "b",
  controller_id: "pair",
  arms: [arm("two", "left"), arm("three", "right")],
};
const directory = createServer((request, response) => {
  const account = request.headers.authorization;
  response.setHeader("Content-Type", "application/json");
  const workspaces = [
    { workspace: { id: "a", name: "Lab" }, role: "admin" },
    { workspace: { id: "b", name: "Bench" }, role: "member" },
  ];
  if (request.url === "/v1/workspaces")
    response.end(
      JSON.stringify({
        workspaces: account === "Bearer empty" ? [] : workspaces,
      }),
    );
  else
    response.end(
      JSON.stringify(
        request.url === "/v1/workspaces/a/robots" ? [solo] : [pair],
      ),
    );
});
let apiOrigin: string;

beforeAll(async () => {
  directory.listen(0, "127.0.0.1");
  await once(directory, "listening");
  const address = directory.address();
  if (!address || typeof address === "string")
    throw new Error("Missing test origin");
  apiOrigin = `http://127.0.0.1:${address.port}`;
});
afterAll(() => {
  directory.close();
});

describe("workspace viewer startup", () => {
  test("opens one bimanual robot without prompting for a wrist or launching the CLI on loopback", async () => {
    const connection = await workspaceViewerConnection(
      apiOrigin,
      { workspace: "bench" },
      { RUA_EXECUTABLE: "/missing/rua" },
    );
    expect(connection.serverUrl).toBe(`${apiOrigin}/v1/controllers/pair`);
    expect(connection.bearerToken).toBeUndefined();
  });
  test("selects a stable arm ID even when two robots use the same local role", async () => {
    const connection = await workspaceViewerConnection(
      apiOrigin,
      { arm: "two" },
      {},
      async () => "token",
    );
    expect(connection.serverUrl).toBe(`${apiOrigin}/v1/controllers/pair`);
    expect(await connection.bearerToken?.()).toBe("token");
    await expect(
      workspaceViewerConnection(apiOrigin, { arm: "left" }, {}),
    ).rejects.toThrow("assigned arm ID");
  });
  test("disambiguates personal aliases by workspace and lists offline robots", async () => {
    await expect(
      workspaceViewerConnection(apiOrigin, { robot: "picker" }, {}),
    ).rejects.toThrow("unique robot ID");
    await expect(
      workspaceViewerConnection(
        apiOrigin,
        { workspace: "Lab", robot: "picker" },
        {},
      ),
    ).resolves.toMatchObject({ serverUrl: `${apiOrigin}/v1/controllers/solo` });
    await expect(workspaceViewerConnection(apiOrigin, {}, {})).rejects.toThrow(
      "rack-b  offline",
    );
  });
  test("explains an empty assignment list", async () => {
    await expect(
      workspaceViewerConnection(apiOrigin, {}, {}, async () => "empty"),
    ).rejects.toThrow("No assigned robots");
  });
});

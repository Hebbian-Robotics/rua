import { once } from "node:events";
import { createServer } from "node:http";
import { afterAll, beforeAll, describe, expect, test } from "vitest";
import { workspaceViewerConnection } from "../src/workspace-connection.js";

const control_group = (id: string, role: string) => ({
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
  control_groups: [control_group("one", "left")],
  cameras: null,
  readiness: "offline",
  reservation: "unknown",
  can_control: true,
};
const pair = {
  ...solo,
  id: "second",
  location_name: "rack-b",
  workspace_id: "b",
  control_groups: [
    control_group("two", "left"),
    control_group("three", "right"),
  ],
};
const directory = createServer((request, response) => {
  const account = request.headers.authorization;
  response.setHeader("Content-Type", "application/json");
  const workspaces = [
    { workspace: { id: "a", name: "Lab" }, role: "admin" },
    { workspace: { id: "b", name: "Bench" }, role: "member" },
  ];
  if (request.url === "/v1/workspaces")
    response.end(JSON.stringify({ workspaces }));
  else
    response.end(
      JSON.stringify(account === "Bearer empty" ? [] : [solo, pair]),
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
    expect(connection.serverUrl).toBe(`${apiOrigin}/v1/robots/second`);
    expect(connection.bearerToken).toBeUndefined();
  });
  test("selects a stable control group ID even when two robots use the same local role", async () => {
    const connection = await workspaceViewerConnection(
      apiOrigin,
      { control_group: "two" },
      {},
      async () => "token",
    );
    expect(connection.serverUrl).toBe(`${apiOrigin}/v1/robots/second`);
    expect(await connection.bearerToken?.()).toBe("token");
    await expect(
      workspaceViewerConnection(apiOrigin, { control_group: "left" }, {}),
    ).rejects.toThrow("assigned control group ID");
  });
  test("disambiguates personal aliases by workspace and lists offline robots", async () => {
    await expect(
      workspaceViewerConnection(apiOrigin, { robot: "picker" }, {}),
    ).rejects.toThrow("Several robots match");
    await expect(
      workspaceViewerConnection(
        apiOrigin,
        { workspace: "Lab", robot: "picker" },
        {},
      ),
    ).resolves.toMatchObject({ serverUrl: `${apiOrigin}/v1/robots/first` });
    await expect(workspaceViewerConnection(apiOrigin, {}, {})).rejects.toThrow(
      "rack-b  offline",
    );
  });
  test("explains an empty assignment list", async () => {
    await expect(
      workspaceViewerConnection(apiOrigin, {}, {}, async () => "empty"),
    ).rejects.toThrow("No robots are available");
  });
});

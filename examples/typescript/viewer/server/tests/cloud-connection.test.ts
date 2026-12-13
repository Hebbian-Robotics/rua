import { once } from "node:events";
import { createServer } from "node:http";
import { afterAll, beforeAll, describe, expect, test } from "vitest";
import { cloudViewerConnection } from "../src/cloud-connection.js";

const assignments = [
  { id: "one", controller_id: "solo" },
  { id: "two", controller_id: "pair" },
  { id: "three", controller_id: "pair" },
  { id: "read-only", controller_id: "partial" },
];
const controllers = [
  { id: "solo", arm_ids: ["left"] },
  { id: "pair", arm_ids: ["left", "right"] },
];
const directory = createServer((request, response) => {
  const account = request.headers.authorization;
  response.setHeader("Content-Type", "application/json");
  const records = request.url === "/v1/arms" ? assignments : controllers;
  response.end(
    JSON.stringify(
      records.slice(
        0,
        account === "Bearer all"
          ? records.length
          : account === "Bearer solo"
            ? 1
            : 0,
      ),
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

function connect(arm?: string, account = "all") {
  return cloudViewerConnection(apiOrigin, arm, {}, async () => account);
}

describe("cloud viewer startup", () => {
  test("connects to the sole assigned arm and reuses the credential", async () => {
    const connection = await connect(undefined, "solo");
    expect(connection.serverUrl).toBe(`${apiOrigin}/v1/controllers/solo`);
    expect(await connection.bearerToken()).toBe("solo");
  });
  test("selects the hardware ID even when two controllers use left", async () => {
    await expect(connect("two")).resolves.toMatchObject({
      serverUrl: `${apiOrigin}/v1/controllers/pair`,
    });
    await expect(connect("left")).rejects.toThrow("That arm is not assigned");
  });
  test("lists only operable choices when startup cannot prompt", async () => {
    await expect(connect()).rejects.toThrow(
      "Use --arm to choose an assigned arm:\none\ntwo\nthree",
    );
    await expect(connect("read-only")).rejects.toThrow(
      "That arm is not assigned",
    );
  });
  test("explains an empty assignment list", async () => {
    await expect(connect(undefined, "empty")).rejects.toThrow(
      "no assigned arms",
    );
  });
  test("provides a sign-in recovery path after CLI discovery fails", async () => {
    await expect(
      cloudViewerConnection(apiOrigin, undefined, {
        RUA_EXECUTABLE: "/missing/rua",
      }),
    ).rejects.toThrow("rua auth login");
  });
});
